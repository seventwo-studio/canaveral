//! Single-node project network authority and platform interfaces.

#[cfg(any(target_os = "linux", test))]
#[path = "linux/dns_tcp.rs"]
mod dns_tcp;
#[cfg(any(target_os = "linux", test))]
#[path = "linux/flows.rs"]
mod flows;
#[cfg(any(target_os = "linux", test))]
mod forwarder;
#[cfg(any(target_os = "linux", test))]
mod ingress_deadline;
mod journal;
#[cfg(any(target_os = "linux", test))]
#[path = "linux/link.rs"]
mod link;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{DnsServer, Linux, LinuxConfig, NetNamespace, Tool};
#[cfg(any(target_os = "linux", test))]
#[path = "linux/policy.rs"]
mod policy;
#[cfg(any(target_os = "linux", test))]
#[path = "linux/range.rs"]
mod range;
mod resolver;

pub use resolver::{resolve, DnsAction, DnsQuestion};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

macro_rules! identity {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(try_from = "Uuid", into = "Uuid")]
        pub struct $name(Uuid);

        impl TryFrom<Uuid> for $name {
            type Error = Error;

            fn try_from(value: Uuid) -> Result<Self, Error> {
                if value.is_nil() {
                    Err(Error::InvalidIdentity)
                } else {
                    Ok(Self(value))
                }
            }
        }

        impl From<$name> for Uuid {
            fn from(value: $name) -> Uuid {
                value.0
            }
        }
    };
}

identity!(ProjectId);
identity!(AttachmentId);
identity!(AssignmentId);

pub type OperationId = NonZeroU64;
pub type Generation = NonZeroU64;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointName(String);

impl TryFrom<String> for EndpointName {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Error> {
        if value.is_empty()
            || value.len() > 63
            || !value.as_bytes()[0].is_ascii_lowercase()
            || value.ends_with('-')
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(Error::InvalidIdentity);
        }
        Ok(Self(value))
    }
}
impl From<EndpointName> for String {
    fn from(value: EndpointName) -> Self {
        value.0
    }
}
impl EndpointName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Network {
    pub project: ProjectId,
    pub generation: Generation,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Range {
    pub base: Ipv4Addr,
    pub prefix: u8,
    pub project_prefix: u8,
}

impl Range {
    fn valid(self) -> bool {
        let base = u32::from(self.base);
        let private = [(0x0a00_0000, 8), (0xac10_0000, 12), (0xc0a8_0000, 16)];
        (16..=28).contains(&self.prefix)
            && (24..=30).contains(&self.project_prefix)
            && self.project_prefix >= self.prefix
            && self.project_prefix - self.prefix <= 10
            && base & (u32::MAX >> self.prefix) == 0
            && private.iter().any(|&(start, prefix)| {
                self.prefix >= prefix && (base ^ start) >> (32 - prefix) == 0
            })
    }

    fn plan(self, project: ProjectId, occupied: impl Iterator<Item = u32>) -> Option<Subnet> {
        let busy: BTreeSet<_> = occupied.collect();
        let slots = 1u32 << (self.project_prefix - self.prefix);
        let hash = Sha256::digest(project.0.as_bytes());
        let index = u32::from_be_bytes(hash[..4].try_into().expect("SHA256 has 32 bytes")) % slots;
        (0..slots)
            .map(|offset| ((index + offset) % slots) << (32 - self.project_prefix))
            .map(|offset| u32::from(self.base) + offset)
            .find(|address| !busy.contains(address))
            .map(|address| Subnet {
                base: Ipv4Addr::from(address),
                prefix: self.project_prefix,
            })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Subnet {
    pub base: Ipv4Addr,
    pub prefix: u8,
}

pub const PROJECT_ROUTING_POOL: Subnet = Subnet {
    base: Ipv4Addr::new(10, 128, 0, 0),
    prefix: 12,
};

impl Subnet {
    pub fn contains(self, address: Ipv4Addr) -> bool {
        self.prefix == 0
            || (self.prefix <= 32
                && (u32::from(self.base) ^ u32::from(address)) >> (32 - self.prefix) == 0)
    }

    pub fn routed(self) -> bool {
        self.prefix == 26
            && PROJECT_ROUTING_POOL.contains(self.base)
            && u32::from(self.base) & 63 == 0
    }

    pub fn usable(self, address: Ipv4Addr) -> bool {
        self.contains(address)
            && (1..31).contains(&self.prefix)
            && (2..(1u32 << (32 - self.prefix)) - 1)
                .contains(&u32::from(address).wrapping_sub(u32::from(self.base)))
    }

    pub fn gateway(self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.base) + 1)
    }

    fn allocate(self, used: impl Iterator<Item = Ipv4Addr>) -> Option<Ipv4Addr> {
        let used: BTreeSet<_> = used.collect();
        let base = u32::from(self.base);
        (2..(1u32 << (32 - self.prefix)) - 1)
            .map(|offset| Ipv4Addr::from(base + offset))
            .find(|address| !used.contains(address))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum Egress {
    #[default]
    None,
    Outbound,
}

/// Deadline in the named local clock domain. The engine supplies the domain.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Deadline {
    pub clock: Uuid,
    pub millis: NonZeroU64,
}

impl Deadline {
    fn valid_at(self, now: Self) -> bool {
        !self.clock.is_nil() && self.clock == now.clock && self.millis > now.millis
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttachmentSpec {
    pub network: Network,
    pub attachment: AttachmentId,
    pub assignment: AssignmentId,
    pub service: EndpointName,
    pub replica: EndpointName,
    pub egress: Egress,
    pub deadline: Option<Deadline>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttachmentHandle {
    network: Network,
    attachment: AttachmentId,
    assignment: AssignmentId,
    token: Uuid,
}

impl AttachmentHandle {
    pub fn attachment(self) -> AttachmentId {
        self.attachment
    }
}

/// Proof from the trusted owner that this consumer no longer owns the handle.
/// Address release additionally requires engine read-back after teardown.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DetachProof {
    pub retired: AttachmentHandle,
    pub evidence: NonZeroU64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Command {
    Ensure(Network),
    EnsureRouted(Network, Subnet),
    Attach(AttachmentSpec),
    AttachRouted(AttachmentSpec, Ipv4Addr),
    Ready(AttachmentHandle, bool),
    Detach(AttachmentHandle, DetachProof),
    Remove(Network),
    Fence(Network, AssignmentId),
    Observe(Network),
    Recover,
    Seal(OperationId),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Refusal {
    Capacity,
    Conflict,
    Retired,
    Stale,
    Held,
    NotEmpty,
    InvalidProof,
    InvalidTarget,
    Expired,
    UncommittedSeal,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum EndpointState {
    Attached,
    Ready,
    Held,
    Fenced,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Endpoint {
    pub spec: AttachmentSpec,
    pub handle: AttachmentHandle,
    pub address: Ipv4Addr,
    pub state: EndpointState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Inventory {
    pub network: Network,
    pub subnet: Subnet,
    pub held: bool,
    pub endpoints: Vec<Endpoint>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Outcome {
    Ensured(Subnet),
    Attached(AttachmentHandle, Ipv4Addr),
    Updated,
    Detached,
    Removed,
    Fenced,
    Observed(Vec<Inventory>),
    Sealed,
    Refused(Refusal),
}

#[derive(Debug)]
pub enum Error {
    InvalidIdentity,
    InvalidRange,
    PrivateRoot,
    AuthorityFloor,
    ReceiptCapacity,
    Journal,
    Io(std::io::Error),
    Engine,
    /// The journal holds networks of the other mode, local bridges for a
    /// routed engine or routed slices for a local one. Their kernel state
    /// lives where this engine does not look, so the host must be drained
    /// before its mode changes.
    ModeChanged(Vec<Network>),
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Journal
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{self:?}")
    }
}
impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TargetIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Effect {
    Ensure(Network, Subnet),
    Attach(Endpoint, Subnet, TargetIdentity),
    Ready(Endpoint, bool),
    RenewDeadline(Endpoint, Deadline),
    Detach(Endpoint),
    Remove(Network, Subnet),
    Fence(Network, AssignmentId, Vec<Endpoint>),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Confirmation {
    Confirmed,
    Absent,
    Unknown,
}

/// The platform holds a dedicated engine namespace for this root.
pub trait Engine {
    type Target;
    fn target_identity(&self, target: &Self::Target) -> Result<TargetIdentity, Error>;
    fn now(&self) -> Result<Deadline, Error>;
    fn admit(&self, spec: &AttachmentSpec, target: &Self::Target) -> Result<(), Refusal>;
    fn apply(
        &mut self,
        root: Uuid,
        effect: &Effect,
        before: Option<&Inventory>,
        after: &Inventory,
        target: Option<&Self::Target>,
    ) -> Result<Confirmation, Error>;
    fn confirm(
        &mut self,
        root: Uuid,
        effect: &Effect,
        after: &Inventory,
    ) -> Result<Confirmation, Error>;
    /// Resolve a persisted intent without a live attachment target.
    /// Absent certifies that the old inventory is intact and no owned effect remains.
    fn recover(
        &mut self,
        root: Uuid,
        effect: &Effect,
        before: Option<&Inventory>,
        after: &Inventory,
    ) -> Result<Confirmation, Error>;
    fn audit(&mut self, root: Uuid, inventory: &Inventory) -> Result<Confirmation, Error>;
    /// Confirm the generation has no ports, routes, rules or reuse-sensitive state.
    fn gone(&mut self, root: Uuid, inventories: &[Inventory]) -> Result<bool, Error>;
    fn check_range(&self, root: Uuid, range: Range, inventories: &[Inventory])
        -> Result<(), Error>;
    fn check_routed_range(
        &self,
        _root: Uuid,
        _subnet: Subnet,
        _inventories: &[Inventory],
    ) -> Result<(), Error> {
        Err(Error::InvalidRange)
    }
    /// Whether project slices are routed over the mesh namespace.
    fn routed(&self) -> bool {
        false
    }
    /// Remove tracked flows to or from one address before it is reused.
    fn drain_address(&self, address: Ipv4Addr) -> Result<(), Error>;
}

/// A future mesh adapter can install current endpoints or withdraw an
/// assignment. The single-node controller never relies on this interface.
pub trait MeshHop {
    fn publish(&mut self, endpoints: &Inventory) -> Result<(), Error>;
    fn withdraw(&mut self, network: Network, assignment: AssignmentId) -> Result<(), Error>;
}

#[derive(Clone, Deserialize, Serialize)]
struct Project {
    network: Network,
    subnet: Subnet,
    removed: bool,
    held: bool,
    endpoints: BTreeMap<AttachmentId, Endpoint>,
}

/// Current authority from committed state outside the network journal.
#[derive(Clone, Debug)]
pub struct AuthorityFloors {
    pub sealed_through: Option<OperationId>,
    pub generations: BTreeMap<ProjectId, Generation>,
    pub retired_networks: BTreeSet<Network>,
    pub retired_attachments: BTreeSet<AttachmentId>,
    pub fenced_assignments: BTreeSet<AssignmentId>,
}

impl AuthorityFloors {
    pub fn new(
        sealed_through: Option<OperationId>,
        generations: BTreeMap<ProjectId, Generation>,
        retired_networks: BTreeSet<Network>,
        retired_attachments: BTreeSet<AttachmentId>,
        fenced_assignments: BTreeSet<AssignmentId>,
    ) -> Self {
        Self {
            sealed_through,
            generations,
            retired_networks,
            retired_attachments,
            fenced_assignments,
        }
    }

    #[cfg(test)]
    fn empty() -> Self {
        Self::new(
            None,
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        )
    }
}

impl Project {
    fn apply_fence(&mut self, assignment: AssignmentId) {
        for endpoint in self
            .endpoints
            .values_mut()
            .filter(|endpoint| endpoint.spec.assignment == assignment)
        {
            endpoint.state = EndpointState::Fenced;
        }
    }

    fn installed(&self) -> Inventory {
        Inventory {
            network: self.network,
            subnet: self.subnet,
            held: false,
            endpoints: self.endpoints.values().cloned().collect(),
        }
    }

    fn inventory(&self, now: Deadline) -> Inventory {
        let endpoints = self
            .endpoints
            .values()
            .cloned()
            .map(|mut endpoint| {
                endpoint.state = if endpoint.state == EndpointState::Fenced
                    || endpoint
                        .spec
                        .deadline
                        .is_some_and(|deadline| !deadline.valid_at(now))
                {
                    EndpointState::Fenced
                } else if self.held {
                    EndpointState::Held
                } else {
                    endpoint.state
                };
                endpoint
            })
            .collect();
        Inventory {
            network: self.network,
            subnet: self.subnet,
            held: self.held,
            endpoints,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Pending {
    id: Option<OperationId>,
    effect: Effect,
    committed: Project,
    success: Outcome,
}

#[derive(Clone, Deserialize, Serialize)]
struct Receipt {
    fingerprint: [u8; 32],
    outcome: Outcome,
}

#[derive(Clone, Deserialize, Serialize)]
struct State {
    root: Uuid,
    range: Range,
    boot: Uuid,
    retired: BTreeSet<AttachmentId>,
    fenced: BTreeSet<AssignmentId>,
    projects: BTreeMap<ProjectId, Project>,
    receipts: BTreeMap<OperationId, Receipt>,
    floor: Option<OperationId>,
    pending: BTreeMap<ProjectId, Pending>,
    fences: BTreeMap<OperationId, (Network, AssignmentId)>,
}

const MAX_PROJECTS: usize = 64;
const MAX_ENDPOINTS: usize = 64;
const MAX_RECEIPTS: usize = 256;
const RESERVED_REFUSALS: usize = 32;
const MAX_FENCED: usize = 4096;

pub struct ProjectNetworks<E> {
    engine: E,
    journal: journal::Journal,
    state: State,
    floors: AuthorityFloors,
    authority_held: bool,
    /// The host-level part of `authority_held`: DNS answers nothing.
    dns_held: bool,
    dns: DnsSnapshot,
}

impl<E: Engine> ProjectNetworks<E> {
    pub fn open(
        path: &Path,
        range: Range,
        floors: &AuthorityFloors,
        engine: E,
    ) -> Result<Self, Error> {
        if !range.valid() || PROJECT_ROUTING_POOL.contains(range.base) {
            return Err(Error::InvalidRange);
        }
        let now = engine.now()?;
        if now.clock.is_nil() {
            return Err(Error::Engine);
        }
        let (journal, state) = journal::Journal::open(
            path,
            State {
                root: Uuid::new_v4(),
                range,
                boot: now.clock,
                retired: BTreeSet::new(),
                fenced: BTreeSet::new(),
                projects: BTreeMap::new(),
                receipts: BTreeMap::new(),
                floor: None,
                pending: BTreeMap::new(),
                fences: BTreeMap::new(),
            },
        )?;
        if state.range != range {
            return Err(Error::InvalidRange);
        }
        // Before recovery: an engine of the other mode would find these
        // networks gone and retire them while their kernel state remains.
        let routed = engine.routed();
        let other_mode: BTreeSet<Network> = state
            .projects
            .values()
            .filter(|project| !project.removed)
            .chain(state.pending.values().map(|pending| &pending.committed))
            .filter(|project| project.subnet.routed() != routed)
            .map(|project| project.network)
            .collect();
        if !other_mode.is_empty() {
            return Err(Error::ModeChanged(other_mode.into_iter().collect()));
        }
        let mut controller = Self {
            engine,
            journal,
            state,
            floors: floors.clone(),
            authority_held: false,
            dns_held: false,
            dns: DnsSnapshot::default(),
        };
        controller.refresh(floors)?;
        controller.check_range()?;
        controller.recover_inventory(now)?;
        for project in controller
            .state
            .projects
            .values_mut()
            .filter(|project| !project.removed)
        {
            project.held = !matches!(
                controller
                    .engine
                    .audit(controller.state.root, &project.installed()),
                Ok(Confirmation::Confirmed)
            );
        }
        controller.publish();
        Ok(controller)
    }

    pub fn execute(
        &mut self,
        id: OperationId,
        command: Command,
        target: Option<&E::Target>,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        self.journal.healthy()?;
        self.refresh(floors)?;
        let authority_held = self.authority_held
            && !matches!(
                command,
                Command::Recover | Command::Fence(..) | Command::Seal(_)
            );
        let identity = match (&command, target) {
            (Command::Attach(_) | Command::AttachRouted(..), Some(target)) => {
                Some(self.engine.target_identity(target)?)
            }
            (Command::Attach(_) | Command::AttachRouted(..), None) | (_, Some(_)) => {
                return Ok(Outcome::Refused(Refusal::InvalidTarget))
            }
            _ => None,
        };
        let serialized = serde_json::to_vec(&(&command, identity)).map_err(|_| Error::Journal)?;
        let fingerprint = Sha256::digest(serialized).into();
        if self
            .state
            .floor
            .max(self.floors.sealed_through)
            .is_some_and(|floor| id <= floor)
        {
            return Ok(Outcome::Refused(Refusal::Retired));
        }
        if let Some(receipt) = self.state.receipts.get(&id) {
            if receipt.fingerprint != fingerprint {
                return Ok(Outcome::Refused(Refusal::Conflict));
            }
            if matches!(receipt.outcome, Outcome::Attached(handle, _) if !self.attachment_is_live(handle))
            {
                return Ok(Outcome::Refused(Refusal::Retired));
            }
            if !authority_held {
                return Ok(receipt.outcome.clone());
            }
        }
        if authority_held {
            return Err(Error::AuthorityFloor);
        }
        self.prune();
        if self.state.receipts.len() >= MAX_RECEIPTS + RESERVED_REFUSALS
            && !matches!(command, Command::Seal(_))
        {
            return Err(Error::ReceiptCapacity);
        }
        if let Command::Seal(through) = command {
            if floors
                .sealed_through
                .is_none_or(|committed| committed < through)
            {
                return Ok(Outcome::Refused(Refusal::UncommittedSeal));
            }
            if through >= id
                || self
                    .state
                    .pending
                    .values()
                    .any(|pending| pending.id.is_some_and(|id| id <= through))
                || self.state.fences.keys().any(|id| *id <= through)
            {
                return if self.state.receipts.len() >= MAX_RECEIPTS + RESERVED_REFUSALS {
                    Err(Error::ReceiptCapacity)
                } else {
                    self.record(id, fingerprint, Outcome::Refused(Refusal::Held))
                };
            }
            if self
                .state
                .receipts
                .keys()
                .filter(|number| **number > through)
                .count()
                >= MAX_RECEIPTS + RESERVED_REFUSALS
            {
                return Err(Error::ReceiptCapacity);
            }
            if self.state.floor.is_none_or(|floor| through > floor) {
                self.state.floor = Some(through);
                self.state.receipts.retain(|number, _| *number > through);
            }
            return self.record(id, fingerprint, Outcome::Sealed);
        }
        if self.state.receipts.len() >= MAX_RECEIPTS
            && !matches!(command, Command::Fence(..) | Command::Recover)
        {
            return self.record(id, fingerprint, Outcome::Refused(Refusal::Capacity));
        }
        let now = self.engine.now()?;
        if matches!(command, Command::Recover | Command::Observe(_)) {
            let only = match command {
                Command::Observe(network) => Some(network),
                _ => None,
            };
            if only.is_none() {
                self.recover_inventory(now)?;
            }
            let mut inventories = Vec::new();
            for project in self.state.projects.values_mut() {
                if project.removed || only.is_some_and(|network| network != project.network) {
                    continue;
                }
                let pending = self.state.pending.contains_key(&project.network.project)
                    || self
                        .state
                        .fences
                        .values()
                        .any(|(network, _)| *network == project.network);
                project.held = pending
                    || self.authority_held
                    || !matches!(
                        self.engine.audit(self.state.root, &project.installed()),
                        Ok(Confirmation::Confirmed)
                    );
                inventories.push(project.inventory(now));
            }
            for pending in self.state.pending.values() {
                if self
                    .state
                    .projects
                    .get(&pending.committed.network.project)
                    .is_none_or(|project| {
                        project.removed || project.network != pending.committed.network
                    })
                    && only.is_none_or(|network| network == pending.committed.network)
                {
                    let mut candidate = pending.committed.clone();
                    candidate.held = true;
                    inventories.push(candidate.inventory(now));
                }
            }
            return self.record(id, fingerprint, Outcome::Observed(inventories));
        }
        if let Command::Fence(network, assignment) = command {
            return self.fence(id, fingerprint, network, assignment);
        }
        let project_id = match &command {
            Command::Attach(spec) | Command::AttachRouted(spec, _) => spec.network.project,
            Command::Ready(handle, _) | Command::Detach(handle, _) => handle.network.project,
            Command::Ensure(network)
            | Command::EnsureRouted(network, _)
            | Command::Remove(network) => network.project,
            _ => unreachable!("commands without a project handled above"),
        };
        if self.state.pending.contains_key(&project_id)
            || self
                .state
                .fences
                .values()
                .any(|(network, _)| network.project == project_id)
        {
            return self.record(id, fingerprint, Outcome::Refused(Refusal::Held));
        }
        match command {
            Command::Ensure(_) => self.check_range()?,
            Command::EnsureRouted(_, subnet) => {
                let inventories = self
                    .state
                    .projects
                    .values()
                    .filter(|project| !project.removed)
                    .map(Project::installed)
                    .collect::<Vec<_>>();
                self.engine
                    .check_routed_range(self.state.root, subnet, &inventories)?;
            }
            _ => {}
        }
        let planned = self.plan(&command, identity, target, now);
        let (effect, committed, success) = match planned {
            Ok(planned) => planned,
            Err(refusal) => return self.record(id, fingerprint, Outcome::Refused(refusal)),
        };
        let before = self.before(project_id);
        let after = committed.installed();
        self.state.pending.insert(
            project_id,
            Pending {
                id: Some(id),
                effect: effect.clone(),
                committed,
                success,
            },
        );
        self.record(id, fingerprint, Outcome::Refused(Refusal::Held))?;
        self.dispatch()?;
        if !matches!(
            self.engine
                .apply(self.state.root, &effect, before.as_ref(), &after, target),
            Ok(Confirmation::Confirmed)
        ) {
            return Ok(Outcome::Refused(Refusal::Held));
        }
        self.complete(project_id)
    }

    /// Read the installed subnet for a reusable, unheld project generation.
    pub fn active_subnet(
        &mut self,
        network: Network,
        floors: &AuthorityFloors,
    ) -> Result<Option<Subnet>, Error> {
        self.refresh(floors)?;
        let now = self.engine.now()?;
        Ok(self
            .active_project(network, now)
            .map(|project| project.subnet))
    }

    /// Replace the cutoff of one exact, still-live attachment. The trusted
    /// caller supplies a new certified deadline. The prior cutoff is the CAS
    /// token and no old renewal can revive the attachment on a replay.
    pub fn renew_deadline(
        &mut self,
        handle: AttachmentHandle,
        previous: Deadline,
        deadline: Deadline,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        self.journal.healthy()?;
        self.refresh(floors)?;
        let now = self.engine.now()?;
        let id = handle.network.project;
        let Some(mut project) = self.active_project(handle.network, now).cloned() else {
            return Ok(Outcome::Refused(Refusal::Held));
        };
        let endpoint = match find_endpoint(&mut project, handle) {
            Ok(endpoint) => endpoint,
            Err(refusal) => return Ok(Outcome::Refused(refusal)),
        };
        if endpoint.state == EndpointState::Fenced
            || !previous.valid_at(now)
            || deadline.clock != previous.clock
            || deadline.millis <= previous.millis
        {
            return Ok(Outcome::Refused(Refusal::Expired));
        }
        if endpoint.spec.deadline == Some(deadline) {
            return Ok(Outcome::Updated);
        }
        if endpoint.spec.deadline != Some(previous) {
            return Ok(Outcome::Refused(Refusal::Stale));
        }
        // The old authority must cover the four-second preflight/dispatch window.
        if previous.millis.get() - now.millis.get() < 4_000 {
            return Ok(Outcome::Refused(Refusal::Expired));
        }
        endpoint.spec.deadline = Some(deadline);
        let effect = Effect::RenewDeadline(endpoint.clone(), previous);
        let before = self.before(id);
        let after = project.installed();
        self.state.pending.insert(
            id,
            Pending {
                id: None,
                effect: effect.clone(),
                committed: project,
                success: Outcome::Updated,
            },
        );
        self.save()?;
        self.dispatch()?;
        if !matches!(
            self.engine
                .apply(self.state.root, &effect, before.as_ref(), &after, None),
            Ok(Confirmation::Confirmed)
        ) {
            return Ok(Outcome::Refused(Refusal::Held));
        }
        self.complete(id)
    }

    fn active_project(&self, network: Network, now: Deadline) -> Option<&Project> {
        let project = self.state.projects.get(&network.project)?;
        (self.journal.healthy().is_ok()
            && !self.authority_held
            && self.state.boot == now.clock
            && project.network == network
            && !project.removed
            && !project.held
            && !self.state.pending.contains_key(&network.project)
            && !self
                .state
                .fences
                .values()
                .any(|(subject, _)| *subject == network))
        .then_some(project)
    }

    fn attachment_is_live(&self, handle: AttachmentHandle) -> bool {
        self.state
            .projects
            .get(&handle.network.project)
            .is_some_and(|project| {
                project
                    .endpoints
                    .get(&handle.attachment)
                    .is_some_and(|endpoint| endpoint.handle == handle)
            })
    }

    fn before(&self, project: ProjectId) -> Option<Inventory> {
        self.state
            .projects
            .get(&project)
            .filter(|project| !project.removed)
            .map(Project::installed)
    }

    /// Scoped, ready addresses for the local resolver. Expiry is evaluated at
    /// lookup even when the caller has not performed recovery. It answers
    /// from the same members as the published resolver view.
    pub fn lookup(&self, network: Network, name: &EndpointName, now: Deadline) -> Vec<Ipv4Addr> {
        if !self.dns_serving() || self.state.boot != now.clock {
            return Vec::new();
        }
        self.state
            .projects
            .get(&network.project)
            .filter(|project| project.network == network)
            .and_then(|project| self.answerable(&network.project, project))
            .map_or_else(Vec::new, |project| ready_addresses(&project, name, now))
    }

    /// Whether DNS may answer on this host at all. This is the authority hold
    /// without its member-level part, which removes only the members it
    /// names (see [`Self::answerable`]).
    fn dns_serving(&self) -> bool {
        self.journal.healthy().is_ok() && !self.dns_held
    }

    /// The members of `project` DNS may name and answer, or None when the
    /// project itself has no authority.
    ///
    /// Project-level: removal, a held project (its installed inventory could
    /// not be confirmed) and a pending Ensure or Remove, which change the
    /// bridge and subnet every member uses. Member-level: a pending Attach,
    /// Ready or Detach removes the member it names, a fence pending on the
    /// project network removes the members of its assignment, and a floor
    /// that retires an attachment or fences an assignment removes those
    /// members. Each of these rewrites only the named member's port, rules
    /// entry or readiness; every other member's committed state stays
    /// installed. A pending deadline renewal removes nothing: the committed
    /// deadline it replaces stays installed and every lookup checks it.
    fn answerable(&self, id: &ProjectId, project: &Project) -> Option<Project> {
        if project.removed || project.held {
            return None;
        }
        let pending = match self.state.pending.get(id).map(|pending| &pending.effect) {
            None | Some(Effect::RenewDeadline(..)) => None,
            Some(
                Effect::Attach(endpoint, ..)
                | Effect::Ready(endpoint, _)
                | Effect::Detach(endpoint),
            ) => Some(endpoint.spec.attachment),
            Some(Effect::Ensure(..) | Effect::Remove(..) | Effect::Fence(..)) => return None,
        };
        let fenced: BTreeSet<_> = self
            .state
            .fences
            .values()
            .filter(|(subject, _)| *subject == project.network)
            .map(|(_, assignment)| *assignment)
            .collect();
        let mut project = project.clone();
        project.endpoints.retain(|_, endpoint| {
            Some(endpoint.spec.attachment) != pending
                && !fenced.contains(&endpoint.spec.assignment)
                && !self.member_stale(endpoint)
        });
        Some(project)
    }

    /// The resolver's view of this controller. It is published at every
    /// journal write and authority refresh, so a resolver that reads it
    /// never waits for an operation in flight.
    pub fn dns(&self) -> DnsSnapshot {
        self.dns.clone()
    }

    /// Take a changed caller floor now instead of at the next operation, and
    /// republish the resolver view with it.
    pub fn refresh_floors(&mut self, floors: &AuthorityFloors) -> Result<(), Error> {
        self.refresh(floors)
    }

    #[cfg(test)]
    fn accepts_forwarded_reply(
        &self,
        handle: AttachmentHandle,
        address: Ipv4Addr,
        now: Deadline,
    ) -> bool {
        self.dns
            .view()
            .accepts_forwarded_reply(handle, address, now)
    }

    fn save(&mut self) -> Result<(), Error> {
        let result = self.journal.save(&self.state);
        self.publish();
        result
    }

    fn dispatch(&mut self) -> Result<(), Error> {
        let result = self.journal.dispatch();
        self.publish();
        result
    }

    /// Publish what DNS may answer: the members [`Self::answerable`] keeps,
    /// while the host serves at all.
    fn publish(&self) {
        let serving = self.dns_serving();
        let projects = self
            .state
            .projects
            .iter()
            .filter(|_| serving)
            .filter_map(|(id, project)| Some((*id, self.answerable(id, project)?)))
            .collect();
        let assignments = self
            .state
            .projects
            .values()
            .chain(
                self.state
                    .pending
                    .values()
                    .map(|pending| &pending.committed),
            )
            .filter(|project| !project.removed)
            .flat_map(|project| project.endpoints.values())
            .filter(|endpoint| endpoint.state != EndpointState::Fenced)
            .map(|endpoint| endpoint.spec.assignment)
            .collect();
        self.dns.publish(DnsView {
            boot: self.state.boot,
            serving,
            projects,
            assignments,
        });
    }

    fn refresh(&mut self, incoming: &AuthorityFloors) -> Result<(), Error> {
        let result = self.refresh_authority(incoming);
        self.publish();
        result
    }

    fn refresh_authority(&mut self, incoming: &AuthorityFloors) -> Result<(), Error> {
        if incoming.generations.len() > MAX_PROJECTS
            || incoming.retired_networks.len() > MAX_FENCED
            || incoming.retired_attachments.len() > MAX_FENCED
            || incoming.fenced_assignments.len() > MAX_FENCED
        {
            self.authority_held = true;
            self.dns_held = true;
            return Err(Error::AuthorityFloor);
        }
        let last_prefix = self.floors.sealed_through;
        self.floors = incoming.clone();
        self.floors.sealed_through = last_prefix.max(incoming.sealed_through);
        let now = self.engine.now()?;
        if now.clock.is_nil() {
            self.authority_held = true;
            self.dns_held = true;
            return Err(Error::Engine);
        }
        self.update_authority_hold(now);
        Ok(())
    }

    fn update_authority_hold(&mut self, now: Deadline) {
        let projects = || {
            self.state
                .projects
                .values()
                .chain(
                    self.state
                        .pending
                        .values()
                        .map(|pending| &pending.committed),
                )
                .filter(|project| !project.removed)
        };
        // A retired network generation, or another boot, holds DNS for the
        // whole host. A floor naming one member holds operations but takes
        // only that member out of DNS.
        self.dns_held = self.state.boot != now.clock
            || projects().any(|project| !self.current(project.network));
        self.authority_held = self.dns_held
            || projects().any(|project| {
                project
                    .endpoints
                    .values()
                    .any(|endpoint| self.member_stale(endpoint))
            });
        // Every caller has saved before this; DNS must see the hold change.
        self.publish();
    }

    fn stale(&self, project: &Project) -> bool {
        !project.removed
            && (!self.current(project.network)
                || project
                    .endpoints
                    .values()
                    .any(|endpoint| self.member_stale(endpoint)))
    }

    /// A floor retired this attachment or fenced this live assignment.
    fn member_stale(&self, endpoint: &Endpoint) -> bool {
        self.floors
            .retired_attachments
            .contains(&endpoint.spec.attachment)
            || (endpoint.state != EndpointState::Fenced
                && self
                    .floors
                    .fenced_assignments
                    .contains(&endpoint.spec.assignment))
    }

    fn check_range(&self) -> Result<(), Error> {
        let inventories: Vec<_> = self
            .state
            .projects
            .values()
            .chain(
                self.state
                    .pending
                    .values()
                    .map(|pending| &pending.committed),
            )
            .filter(|project| !project.removed)
            .map(Project::installed)
            .collect();
        self.engine
            .check_range(self.state.root, self.state.range, &inventories)
    }

    fn prune(&mut self) {
        let floors = &self.floors;
        let pending = &self.state.pending;
        self.state.projects.retain(|id, project| {
            !project.removed
                || pending.contains_key(id)
                || floors
                    .generations
                    .get(id)
                    .is_none_or(|floor| *floor <= project.network.generation)
        });
        self.state
            .retired
            .retain(|attachment| !floors.retired_attachments.contains(attachment));
        self.state
            .fenced
            .retain(|assignment| !floors.fenced_assignments.contains(assignment));
    }

    fn recover_inventory(&mut self, now: Deadline) -> Result<(), Error> {
        let rebooted = self.state.boot != now.clock;
        let ids: BTreeSet<_> = self
            .state
            .projects
            .values()
            .filter(|project| !project.removed)
            .map(|project| project.network.project)
            .chain(
                self.state
                    .pending
                    .iter()
                    .filter(|(_, pending)| rebooted || self.stale(&pending.committed))
                    .map(|(id, _)| *id),
            )
            .collect();
        for id in ids {
            let before = self.before(id);
            let pending = self.state.pending.get(&id);
            let mut inventories = Vec::new();
            if let Some(before) = before {
                inventories.push(before);
            }
            if let Some(pending) = pending {
                inventories.push(pending.committed.installed());
            }
            if matches!(self.engine.gone(self.state.root, &inventories), Ok(true)) {
                self.retire_missing(id, &inventories)?;
            }
        }
        if rebooted
            && self.state.pending.is_empty()
            && self.state.projects.values().all(|project| project.removed)
        {
            self.state.boot = now.clock;
            self.save()?;
        }
        if self.state.boot == now.clock {
            self.reconcile()?;
        }
        self.update_authority_hold(now);
        Ok(())
    }

    fn retire_missing(&mut self, id: ProjectId, inventories: &[Inventory]) -> Result<(), Error> {
        self.state
            .retired
            .extend(inventories.iter().flat_map(|inventory| {
                inventory
                    .endpoints
                    .iter()
                    .map(|endpoint| endpoint.spec.attachment)
            }));
        if let Some(pending) = self.state.pending.remove(&id) {
            if let Some(operation) = pending.id {
                let receipt = self
                    .state
                    .receipts
                    .get_mut(&operation)
                    .ok_or(Error::Journal)?;
                receipt.outcome = if matches!(pending.effect, Effect::Remove(..)) {
                    Outcome::Removed
                } else {
                    Outcome::Refused(Refusal::Retired)
                };
            }
            self.state.projects.insert(id, pending.committed);
        }
        let project = self.state.projects.get_mut(&id).ok_or(Error::Journal)?;
        project.removed = true;
        project.endpoints.clear();
        let requests: Vec<_> = self
            .state
            .fences
            .iter()
            .filter(|(_, (network, _))| network.project == id)
            .map(|(id, (_, assignment))| (*id, *assignment))
            .collect();
        for (fence, assignment) in requests {
            self.state.fenced.insert(assignment);
            self.state.fences.remove(&fence);
            self.state
                .receipts
                .get_mut(&fence)
                .ok_or(Error::Journal)?
                .outcome = Outcome::Fenced;
        }
        self.prune();
        self.save()
    }

    fn current(&self, network: Network) -> bool {
        !self.floors.retired_networks.contains(&network)
            && self
                .floors
                .generations
                .get(&network.project)
                .is_none_or(|floor| network.generation >= *floor)
    }

    fn record(
        &mut self,
        id: OperationId,
        fingerprint: [u8; 32],
        outcome: Outcome,
    ) -> Result<Outcome, Error> {
        self.prune();
        self.state.receipts.insert(
            id,
            Receipt {
                fingerprint,
                outcome: outcome.clone(),
            },
        );
        self.save()?;
        Ok(outcome)
    }

    fn fence(
        &mut self,
        id: OperationId,
        fingerprint: [u8; 32],
        network: Network,
        assignment: AssignmentId,
    ) -> Result<Outcome, Error> {
        let project = self
            .state
            .projects
            .get(&network.project)
            .filter(|project| !project.removed && project.network == network)
            .or_else(|| {
                self.state
                    .pending
                    .get(&network.project)
                    .filter(|pending| {
                        pending.committed.network == network && !pending.committed.removed
                    })
                    .map(|pending| &pending.committed)
            });
        if project.is_none() {
            return self.record(id, fingerprint, Outcome::Refused(Refusal::Stale));
        }
        let requested: BTreeSet<_> = self
            .state
            .fences
            .values()
            .map(|(_, assignment)| *assignment)
            .collect();
        if self.state.fenced.union(&requested).count() >= MAX_FENCED
            && !self.state.fenced.contains(&assignment)
            && !self.floors.fenced_assignments.contains(&assignment)
            && !requested.contains(&assignment)
        {
            return self.record(id, fingerprint, Outcome::Refused(Refusal::Capacity));
        }
        self.state.fences.insert(id, (network, assignment));
        self.record(id, fingerprint, Outcome::Refused(Refusal::Held))?;
        self.dispatch()?;
        self.apply_fence(id)?;
        Ok(self.state.receipts[&id].outcome.clone())
    }

    fn apply_fence(&mut self, id: OperationId) -> Result<(), Error> {
        let (network, assignment) = self.state.fences[&id];
        let pending = self.state.pending.get(&network.project);
        let before = self
            .before(network.project)
            .or_else(|| pending.map(|pending| pending.committed.installed()))
            .ok_or(Error::Journal)?;
        let mut restricted = before.clone();
        let requests: Vec<_> = self
            .state
            .fences
            .iter()
            .filter(|(_, (subject, _))| *subject == network)
            .map(|(id, (_, assignment))| (*id, *assignment))
            .collect();
        let assignments: BTreeSet<_> = requests.iter().map(|(_, assignment)| *assignment).collect();
        // Keep only ports authorised in both possible inventories. In particular,
        // fencing cannot enable an unfinished attach or revive a pending detach.
        restricted.endpoints.retain(|endpoint| {
            pending.is_none_or(|pending| {
                pending
                    .committed
                    .endpoints
                    .contains_key(&endpoint.spec.attachment)
            })
        });
        for endpoint in &mut restricted.endpoints {
            if assignments.contains(&endpoint.spec.assignment)
                || self
                    .floors
                    .fenced_assignments
                    .contains(&endpoint.spec.assignment)
                || self
                    .floors
                    .retired_attachments
                    .contains(&endpoint.spec.attachment)
                || !self.current(network)
            {
                endpoint.state = EndpointState::Fenced;
            }
        }
        let affected = restricted
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.spec.assignment == assignment)
            .cloned()
            .collect();
        let effect = Effect::Fence(network, assignment, affected);
        if matches!(
            self.engine
                .apply(self.state.root, &effect, Some(&before), &restricted, None),
            Ok(Confirmation::Confirmed)
        ) {
            for (id, assignment) in requests {
                self.state.fenced.insert(assignment);
                if let Some(project) = self
                    .state
                    .projects
                    .get_mut(&network.project)
                    .filter(|project| project.network == network)
                {
                    project.apply_fence(assignment);
                }
                if let Some(pending) = self.state.pending.get_mut(&network.project) {
                    pending.committed.apply_fence(assignment);
                }
                self.state.fences.remove(&id);
                self.state
                    .receipts
                    .get_mut(&id)
                    .ok_or(Error::Journal)?
                    .outcome = Outcome::Fenced;
            }
            if let Some(project) = self
                .state
                .projects
                .get_mut(&network.project)
                .filter(|project| !project.removed && project.network == network)
            {
                project.held = self.state.pending.contains_key(&network.project)
                    || !matches!(
                        self.engine.audit(self.state.root, &project.installed()),
                        Ok(Confirmation::Confirmed)
                    );
            }
            self.prune();
            self.save()?;
            let now = self.engine.now()?;
            self.update_authority_hold(now);
        }
        Ok(())
    }

    fn reconcile(&mut self) -> Result<(), Error> {
        let mut seen = BTreeSet::new();
        for (id, (network, _)) in self.state.fences.clone() {
            if seen.insert(network) {
                self.apply_fence(id)?;
            }
        }
        for project in self.state.pending.keys().copied().collect::<Vec<_>>() {
            if self
                .state
                .fences
                .values()
                .any(|(network, _)| network.project == project)
            {
                continue;
            }
            let pending = &self.state.pending[&project];
            if self.stale(&pending.committed) && !matches!(pending.effect, Effect::Detach(..)) {
                continue;
            }
            let before = self.before(project);
            let resolution = self.engine.recover(
                self.state.root,
                &pending.effect,
                before.as_ref(),
                &pending.committed.installed(),
            );
            match resolution {
                Ok(Confirmation::Confirmed) => {
                    self.complete(project)?;
                }
                Ok(Confirmation::Absent) => {
                    let pending = self.state.pending.remove(&project).ok_or(Error::Journal)?;
                    // Attach needs a new, live namespace descriptor. The old ID
                    // keeps its receipt and the caller can retry with a fresh ID.
                    if let Some(id) = pending.id {
                        self.state
                            .receipts
                            .get_mut(&id)
                            .ok_or(Error::Journal)?
                            .outcome = Outcome::Refused(Refusal::InvalidTarget);
                    }
                    self.save()?;
                }
                Ok(Confirmation::Unknown) | Err(_) => {}
            }
        }
        Ok(())
    }

    /// Clean a quarantined address or retire the exact empty network of a
    /// slice control has retired. Control commits only routed slices; the
    /// journal decides how the host network behind one is cleaned:
    ///
    /// - a routed network must hold that exact slice;
    /// - a local network of the same generation is the slice's local
    ///   network and is cleaned by its own subnet, and the slice's routed
    ///   address never backed it;
    /// - a removed network of the other mode was confirmed gone by the
    ///   engine that owned it, which this engine cannot observe;
    /// - a removed or newer record of another generation means this
    ///   generation is no longer installed.
    ///
    /// The operation has a journaled terminal state and needs no caller
    /// receipt, so repeated confirmed sweep passes cost no receipt slots.
    pub fn cleanup_slice(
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
        let known = self
            .state
            .projects
            .get(&network.project)
            .filter(|known| {
                known.network == network
                    || !(known.removed || known.network.generation > network.generation)
            })
            .cloned();
        if let Some(known) = &known {
            if known.network != network
                || known.held
                || (known.subnet.routed() && known.subnet != subnet)
            {
                return Ok(false);
            }
        }
        let local = known.as_ref().is_some_and(|known| !known.subnet.routed());
        if let Some(address) = address {
            if local {
                return Ok(true);
            }
            if !subnet.usable(address)
                || known.as_ref().is_some_and(|known| {
                    known
                        .endpoints
                        .values()
                        .any(|endpoint| endpoint.address == address)
                })
            {
                return Ok(false);
            }
            self.engine.drain_address(address)?;
            return Ok(true);
        }
        if let Some(project) = known.as_ref().filter(|project| !project.removed) {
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
        if known
            .as_ref()
            .is_some_and(|known| known.subnet.routed() != self.engine.routed())
        {
            return Ok(true);
        }
        let subnet = known.map_or(subnet, |known| known.subnet);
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

    fn complete(&mut self, project: ProjectId) -> Result<Outcome, Error> {
        let mut pending = self.state.pending.remove(&project).ok_or(Error::Journal)?;
        if let Effect::Detach(endpoint) = &pending.effect {
            self.state.retired.insert(endpoint.spec.attachment);
            pending.committed.held = !matches!(
                self.engine
                    .audit(self.state.root, &pending.committed.installed()),
                Ok(Confirmation::Confirmed)
            );
        }
        self.state.projects.insert(project, pending.committed);
        self.prune();
        if let Some(id) = pending.id {
            self.state
                .receipts
                .get_mut(&id)
                .ok_or(Error::Journal)?
                .outcome = pending.success.clone();
        }
        self.save()?;
        Ok(pending.success)
    }

    fn plan(
        &self,
        command: &Command,
        identity: Option<TargetIdentity>,
        target: Option<&E::Target>,
        now: Deadline,
    ) -> Result<(Effect, Project, Outcome), Refusal> {
        match command {
            Command::Ensure(network) => return self.plan_ensure(*network, None),
            Command::EnsureRouted(network, subnet) => {
                return self.plan_ensure(*network, Some(*subnet))
            }
            _ => {}
        }
        let network = match command {
            Command::Attach(spec) | Command::AttachRouted(spec, _) => spec.network,
            Command::Ready(handle, _) | Command::Detach(handle, _) => handle.network,
            Command::Remove(network) | Command::Fence(network, _) => *network,
            _ => return Err(Refusal::Stale),
        };
        let mut project = self
            .state
            .projects
            .get(&network.project)
            .filter(|project| !project.removed && project.network == network)
            .cloned()
            .ok_or(Refusal::Stale)?;
        if project.held && !matches!(command, Command::Detach(..)) {
            return Err(Refusal::Held);
        }
        let (effect, outcome) = match command {
            Command::Attach(spec) | Command::AttachRouted(spec, _) => {
                if self
                    .state
                    .projects
                    .values()
                    .map(|project| project.endpoints.len())
                    .sum::<usize>()
                    + self
                        .state
                        .pending
                        .values()
                        .filter(|pending| matches!(pending.effect, Effect::Attach(..)))
                        .count()
                    >= MAX_ENDPOINTS
                {
                    return Err(Refusal::Capacity);
                }
                if self.state.fenced.contains(&spec.assignment)
                    || self.floors.fenced_assignments.contains(&spec.assignment)
                    || self
                        .state
                        .fences
                        .values()
                        .any(|(_, assignment)| *assignment == spec.assignment)
                    || spec
                        .deadline
                        .is_some_and(|deadline| !deadline.valid_at(now))
                {
                    return Err(Refusal::Expired);
                }
                if self.floors.retired_attachments.contains(&spec.attachment)
                    || self.state.retired.contains(&spec.attachment)
                {
                    return Err(Refusal::Retired);
                }
                if self
                    .state
                    .projects
                    .values()
                    .chain(
                        self.state
                            .pending
                            .values()
                            .map(|pending| &pending.committed),
                    )
                    .any(|other| {
                        other.endpoints.values().any(|endpoint| {
                            endpoint.spec.attachment == spec.attachment
                                || endpoint.spec.assignment == spec.assignment
                                    && (other.network != spec.network
                                        || endpoint.spec.deadline != spec.deadline)
                        })
                    })
                {
                    return Err(Refusal::Conflict);
                }
                if self.state.retired.len()
                    + self
                        .state
                        .projects
                        .values()
                        .map(|project| project.endpoints.len())
                        .sum::<usize>()
                    + self
                        .state
                        .pending
                        .values()
                        .filter(|pending| matches!(pending.effect, Effect::Attach(..)))
                        .count()
                    >= MAX_FENCED
                {
                    return Err(Refusal::Capacity);
                }
                if spec.service == spec.replica
                    || project.endpoints.contains_key(&spec.attachment)
                    || project.endpoints.values().any(|endpoint| {
                        endpoint.spec.replica == spec.replica
                            || endpoint.spec.service == spec.replica
                            || endpoint.spec.replica == spec.service
                    })
                {
                    return Err(Refusal::Conflict);
                }
                self.engine
                    .admit(spec, target.ok_or(Refusal::InvalidTarget)?)?;
                let address = match command {
                    Command::AttachRouted(_, address) => {
                        if !project.subnet.routed()
                            || !project.subnet.usable(*address)
                            || spec.egress != Egress::None
                            || spec.deadline.is_none()
                            || project
                                .endpoints
                                .values()
                                .any(|endpoint| endpoint.address == *address)
                        {
                            return Err(Refusal::Conflict);
                        }
                        *address
                    }
                    _ => {
                        if project.subnet.routed() {
                            return Err(Refusal::Conflict);
                        }
                        project
                            .subnet
                            .allocate(project.endpoints.values().map(|endpoint| endpoint.address))
                            .ok_or(Refusal::Capacity)?
                    }
                };
                let handle = AttachmentHandle {
                    network,
                    attachment: spec.attachment,
                    assignment: spec.assignment,
                    token: Uuid::new_v4(),
                };
                let endpoint = Endpoint {
                    spec: spec.clone(),
                    handle,
                    address,
                    state: EndpointState::Attached,
                };
                project.endpoints.insert(spec.attachment, endpoint.clone());
                (
                    Effect::Attach(
                        endpoint,
                        project.subnet,
                        identity.ok_or(Refusal::InvalidTarget)?,
                    ),
                    Outcome::Attached(handle, address),
                )
            }
            Command::Ready(handle, ready) => {
                let endpoint = find_endpoint(&mut project, *handle)?;
                if endpoint.state == EndpointState::Fenced
                    || endpoint
                        .spec
                        .deadline
                        .is_some_and(|deadline| !deadline.valid_at(now))
                {
                    return Err(Refusal::Expired);
                }
                endpoint.state = if *ready {
                    EndpointState::Ready
                } else {
                    EndpointState::Attached
                };
                (Effect::Ready(endpoint.clone(), *ready), Outcome::Updated)
            }
            Command::Detach(handle, proof) => {
                if proof.retired != *handle {
                    return Err(Refusal::InvalidProof);
                }
                let endpoint = find_endpoint(&mut project, *handle)?.clone();
                project.endpoints.remove(&handle.attachment);
                (Effect::Detach(endpoint), Outcome::Detached)
            }
            Command::Remove(_) => {
                if !project.endpoints.is_empty() {
                    return Err(Refusal::NotEmpty);
                }
                project.removed = true;
                (Effect::Remove(network, project.subnet), Outcome::Removed)
            }
            _ => return Err(Refusal::Stale),
        };
        Ok((effect, project, outcome))
    }

    fn plan_ensure(
        &self,
        network: Network,
        routed: Option<Subnet>,
    ) -> Result<(Effect, Project, Outcome), Refusal> {
        if !self.current(network) {
            return Err(Refusal::Stale);
        }
        if let Some(project) = self.state.projects.get(&network.project) {
            if !project.removed || project.network.generation >= network.generation {
                return Err(Refusal::Stale);
            }
        }
        let pending_ensures = self
            .state
            .pending
            .values()
            .filter(|pending| matches!(pending.effect, Effect::Ensure(..)))
            .count();
        let active = self
            .state
            .projects
            .values()
            .filter(|project| !project.removed)
            .count();
        if active + pending_ensures >= MAX_PROJECTS
            || (self.state.projects.len() + pending_ensures >= MAX_FENCED
                && !self.state.projects.contains_key(&network.project))
        {
            return Err(Refusal::Capacity);
        }
        let mut occupied = self
            .state
            .projects
            .values()
            .chain(
                self.state
                    .pending
                    .values()
                    .map(|pending| &pending.committed),
            )
            .filter(|project| !project.removed)
            .map(|project| project.subnet);
        let subnet = if let Some(subnet) = routed {
            if !subnet.routed()
                || occupied.any(|other| other.contains(subnet.base) || subnet.contains(other.base))
            {
                return Err(Refusal::Conflict);
            }
            subnet
        } else {
            self.state
                .range
                .plan(
                    network.project,
                    occupied.map(|subnet| u32::from(subnet.base)),
                )
                .ok_or(Refusal::Capacity)?
        };
        Ok((
            Effect::Ensure(network, subnet),
            Project {
                network,
                subnet,
                removed: false,
                held: false,
                endpoints: BTreeMap::new(),
            },
            Outcome::Ensured(subnet),
        ))
    }
}

fn find_endpoint(
    project: &mut Project,
    handle: AttachmentHandle,
) -> Result<&mut Endpoint, Refusal> {
    project
        .endpoints
        .get_mut(&handle.attachment)
        .filter(|endpoint| endpoint.handle == handle)
        .ok_or(Refusal::Stale)
}

fn ready_addresses(project: &Project, name: &EndpointName, now: Deadline) -> Vec<Ipv4Addr> {
    project
        .endpoints
        .values()
        .filter(|endpoint| {
            endpoint.state == EndpointState::Ready
                && (&endpoint.spec.service == name || &endpoint.spec.replica == name)
                && endpoint
                    .spec
                    .deadline
                    .is_none_or(|deadline| deadline.valid_at(now))
        })
        .map(|endpoint| endpoint.address)
        .collect()
}

/// What the project resolver may answer: the controller's committed state as
/// of its last journal write or authority refresh.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct DnsView {
    boot: Uuid,
    serving: bool,
    projects: BTreeMap<ProjectId, Project>,
    /// Every assignment with an unfenced endpoint, so a newer caller floor
    /// removes its members as the controller's own refresh would.
    assignments: BTreeSet<AssignmentId>,
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Default)]
struct DnsAuthority {
    view: Arc<DnsView>,
    fenced: BTreeSet<AssignmentId>,
    /// `view` without the members of `fenced`, kept until either changes.
    filtered: Option<Arc<DnsView>>,
}

/// The published resolver view. The controller replaces it under a lock it
/// holds only for the swap, and the resolver reads it without the
/// controller.
#[derive(Clone, Default)]
pub struct DnsSnapshot(Arc<Mutex<DnsAuthority>>);

impl DnsSnapshot {
    /// Replace the assignments the caller's floor fences. Until the
    /// controller refreshes with that floor, their members are left out of
    /// every view, as queriers and as answers. A caller with more than one
    /// thread adding assignments uses `fence_more` and `unfence` instead:
    /// a replacement drops what another thread added and has not committed.
    pub fn fence(&self, fenced: &BTreeSet<AssignmentId>) {
        self.change(|set| set.clone_from(fenced));
    }

    /// Add assignments to the fenced set without dropping any.
    pub fn fence_more(&self, fenced: &BTreeSet<AssignmentId>) {
        self.change(|set| set.extend(fenced.iter().copied()));
    }

    /// Remove only these assignments from the fenced set.
    pub fn unfence(&self, assignments: &BTreeSet<AssignmentId>) {
        self.change(|set| set.retain(|assignment| !assignments.contains(assignment)));
    }

    /// The assignments fenced ahead of the controller.
    pub fn fenced(&self) -> BTreeSet<AssignmentId> {
        self.0
            .lock()
            .map(|authority| authority.fenced.clone())
            .unwrap_or_default()
    }

    fn change(&self, change: impl FnOnce(&mut BTreeSet<AssignmentId>)) {
        if let Ok(mut authority) = self.0.lock() {
            change(&mut authority.fenced);
            authority.filtered = None;
        }
    }

    fn publish(&self, view: DnsView) {
        if let Ok(mut authority) = self.0.lock() {
            authority.view = Arc::new(view);
            authority.filtered = None;
        }
    }

    /// The current view without the caller-fenced members, or one that
    /// answers nothing.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn view(&self) -> Arc<DnsView> {
        let Ok(mut authority) = self.0.lock() else {
            return Arc::default();
        };
        if authority.view.assignments.is_disjoint(&authority.fenced) {
            return authority.view.clone();
        }
        let DnsAuthority {
            view,
            fenced,
            filtered,
        } = &mut *authority;
        filtered
            .get_or_insert_with(|| Arc::new(view.without(fenced)))
            .clone()
    }
}

/// What one query from a project member gets.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum DnsServe {
    /// Send it unless this deadline has passed by then.
    Reply(Vec<u8>, Option<Deadline>),
    Forward(AttachmentHandle),
    Drop,
}

#[cfg(any(target_os = "linux", test))]
impl DnsView {
    /// This view without the members of `fenced`.
    fn without(&self, fenced: &BTreeSet<AssignmentId>) -> Self {
        let mut view = self.clone();
        for project in view.projects.values_mut() {
            project
                .endpoints
                .retain(|_, endpoint| !fenced.contains(&endpoint.spec.assignment));
        }
        view.assignments
            .retain(|assignment| !fenced.contains(assignment));
        view
    }

    fn project(&self, network: Network, now: Deadline) -> Option<&Project> {
        if !self.serving || self.boot != now.clock {
            return None;
        }
        self.projects
            .get(&network.project)
            .filter(|project| project.network == network)
    }

    fn endpoint(&self, network: Network, address: Ipv4Addr, now: Deadline) -> Option<&Endpoint> {
        self.project(network, now)?
            .endpoints
            .values()
            .find(|endpoint| {
                endpoint.address == address
                    && matches!(
                        endpoint.state,
                        EndpointState::Ready | EndpointState::Attached
                    )
                    && endpoint
                        .spec
                        .deadline
                        .is_none_or(|deadline| deadline.valid_at(now))
            })
    }

    pub(crate) fn accepts_forwarded_reply(
        &self,
        handle: AttachmentHandle,
        address: Ipv4Addr,
        now: Deadline,
    ) -> bool {
        self.endpoint(handle.network, address, now)
            .is_some_and(|endpoint| {
                endpoint.handle == handle && endpoint.spec.egress == Egress::Outbound
            })
    }

    pub(crate) fn ready(
        &self,
        network: Network,
        name: &EndpointName,
        now: Deadline,
    ) -> Vec<Ipv4Addr> {
        self.project(network, now)
            .map_or_else(Vec::new, |project| ready_addresses(project, name, now))
    }

    /// Current endpoints the caller's committed evidence selects. None means
    /// unavailable evidence, which answers SERVFAIL.
    pub(crate) fn committed(
        &self,
        network: Network,
        name: &EndpointName,
        now: Deadline,
        handles: &[AttachmentHandle],
    ) -> Option<Vec<Ipv4Addr>> {
        let project = self.project(network, now)?;
        let addresses: Vec<_> = handles
            .iter()
            .filter_map(|handle| {
                project
                    .endpoints
                    .get(&handle.attachment())
                    .filter(|endpoint| endpoint.handle == *handle)
            })
            .filter(|endpoint| {
                endpoint.state != EndpointState::Fenced
                    && (&endpoint.spec.service == name || &endpoint.spec.replica == name)
                    && endpoint
                        .spec
                        .deadline
                        .is_some_and(|deadline| deadline.valid_at(now))
            })
            .map(|endpoint| endpoint.address)
            .collect();
        // Committed evidence named these endpoints, so the service exists.
        // A fenced or expired attachment is unavailable, not absent.
        (!addresses.is_empty()).then_some(addresses)
    }

    /// Answer one query that arrived on `network`'s listener from `source`.
    pub(crate) fn serve(
        &self,
        network: Network,
        source: Ipv4Addr,
        query: &[u8],
        now: Deadline,
        upstream: bool,
        mut lookup: impl FnMut(&Self, Network, &EndpointName, Deadline) -> Option<Vec<Ipv4Addr>>,
    ) -> DnsServe {
        let Some(endpoint) = self.endpoint(network, source, now) else {
            return DnsServe::Drop;
        };
        let outbound = endpoint.spec.egress == Egress::Outbound && upstream;
        match crate::resolver::resolve_checked(query, outbound, |name| {
            lookup(self, network, name, now)
        }) {
            DnsAction::Reply(reply) => DnsServe::Reply(reply, endpoint.spec.deadline),
            DnsAction::Forward if upstream => DnsServe::Forward(endpoint.handle),
            DnsAction::Forward | DnsAction::Drop => DnsServe::Drop,
        }
    }
}

#[cfg(test)]
mod tests;
