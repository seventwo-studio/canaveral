//! Single-node project network authority and platform interfaces.

mod journal;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Linux, LinuxConfig, NetNamespace, Tool};
#[cfg(any(target_os = "linux", test))]
#[path = "linux/policy.rs"]
mod policy;
mod resolver;

pub use resolver::{resolve, DnsAction, DnsQuestion};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::num::NonZeroU64;
use std::path::Path;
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

impl Subnet {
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
    Attach(AttachmentSpec),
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
    fenced: BTreeSet<AssignmentId>,
    retired: BTreeSet<AttachmentId>,
}

/// Current authority from committed state outside the network journal.
#[derive(Clone, Debug)]
pub struct AuthorityFloors {
    pub sealed_through: Option<OperationId>,
    pub generations: BTreeMap<ProjectId, Generation>,
    pub retired_networks: BTreeSet<Network>,
    pub retired_attachments: BTreeSet<AttachmentId>,
}

impl AuthorityFloors {
    pub fn new(
        sealed_through: Option<OperationId>,
        generations: BTreeMap<ProjectId, Generation>,
        retired_networks: BTreeSet<Network>,
        retired_attachments: BTreeSet<AttachmentId>,
    ) -> Self {
        Self {
            sealed_through,
            generations,
            retired_networks,
            retired_attachments,
        }
    }

    #[cfg(test)]
    fn empty() -> Self {
        Self::new(None, BTreeMap::new(), BTreeSet::new(), BTreeSet::new())
    }
}

impl Project {
    fn apply_fence(&mut self, assignment: AssignmentId) {
        self.fenced.insert(assignment);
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
    id: OperationId,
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
}

impl<E: Engine> ProjectNetworks<E> {
    pub fn open(
        path: &Path,
        range: Range,
        floors: &AuthorityFloors,
        engine: E,
    ) -> Result<Self, Error> {
        if !range.valid() {
            return Err(Error::InvalidRange);
        }
        let (journal, state) = journal::Journal::open(
            path,
            State {
                root: Uuid::new_v4(),
                range,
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
        let mut controller = Self {
            engine,
            journal,
            state,
            floors: floors.clone(),
            authority_held: false,
        };
        controller.refresh(floors)?;
        controller.reconcile()?;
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
        let identity = match (&command, target) {
            (Command::Attach(_), Some(target)) => Some(self.engine.target_identity(target)?),
            (Command::Attach(_), None) | (_, Some(_)) => {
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
            return Ok(if receipt.fingerprint == fingerprint {
                receipt.outcome.clone()
            } else {
                Outcome::Refused(Refusal::Conflict)
            });
        }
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
                    .any(|pending| pending.id <= through)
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
        if self.state.receipts.len() >= MAX_RECEIPTS && !matches!(command, Command::Fence(..)) {
            return self.record(id, fingerprint, Outcome::Refused(Refusal::Capacity));
        }
        let now = self.engine.now()?;
        if matches!(command, Command::Recover | Command::Observe(_)) {
            let only = match command {
                Command::Observe(network) => Some(network),
                _ => None,
            };
            if only.is_none() {
                self.reconcile()?;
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
            Command::Attach(spec) => spec.network.project,
            Command::Ready(handle, _) | Command::Detach(handle, _) => handle.network.project,
            Command::Ensure(network) | Command::Remove(network) => network.project,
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
                id,
                effect: effect.clone(),
                committed,
                success,
            },
        );
        self.record(id, fingerprint, Outcome::Refused(Refusal::Held))?;
        self.journal.dispatch()?;
        if !matches!(
            self.engine
                .apply(self.state.root, &effect, before.as_ref(), &after, target),
            Ok(Confirmation::Confirmed)
        ) {
            return Ok(Outcome::Refused(Refusal::Held));
        }
        self.complete(project_id)
    }

    fn before(&self, project: ProjectId) -> Option<Inventory> {
        self.state
            .projects
            .get(&project)
            .filter(|project| !project.removed)
            .map(Project::installed)
    }

    /// Scoped, ready addresses for the local resolver. Expiry is evaluated at
    /// lookup even when the caller has not performed recovery.
    pub fn lookup(&self, network: Network, name: &EndpointName, now: Deadline) -> Vec<Ipv4Addr> {
        let Some(project) = self.state.projects.get(&network.project) else {
            return Vec::new();
        };
        if self.journal.healthy().is_err()
            || self.authority_held
            || project.network != network
            || project.removed
            || project.held
            || self.state.pending.contains_key(&network.project)
            || self
                .state
                .fences
                .values()
                .any(|(subject, _)| *subject == network)
        {
            return Vec::new();
        }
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

    fn refresh(&mut self, incoming: &AuthorityFloors) -> Result<(), Error> {
        if incoming.generations.len() > MAX_PROJECTS
            || incoming.retired_networks.len() > MAX_FENCED
            || incoming.retired_attachments.len() > MAX_FENCED
        {
            self.authority_held = true;
            return Err(Error::AuthorityFloor);
        }
        let last_prefix = self.floors.sealed_through;
        self.floors = incoming.clone();
        self.floors.sealed_through = last_prefix.max(incoming.sealed_through);
        self.authority_held = self
            .state
            .projects
            .values()
            .filter(|project| !project.removed)
            .any(|project| {
                !self.current(project.network)
                    || project
                        .endpoints
                        .keys()
                        .any(|id| self.floors.retired_attachments.contains(id))
            })
            || self.state.pending.values().any(|pending| {
                !pending.committed.removed
                    && (!self.current(pending.committed.network)
                        || pending
                            .committed
                            .endpoints
                            .keys()
                            .any(|id| self.floors.retired_attachments.contains(id)))
            });
        if self.authority_held {
            Err(Error::AuthorityFloor)
        } else {
            Ok(())
        }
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
        self.state.receipts.insert(
            id,
            Receipt {
                fingerprint,
                outcome: outcome.clone(),
            },
        );
        self.journal.save(&self.state)?;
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
        let Some(project) = project else {
            return self.record(id, fingerprint, Outcome::Refused(Refusal::Stale));
        };
        let requested: BTreeSet<_> = self
            .state
            .fences
            .values()
            .filter(|(subject, _)| *subject == network)
            .map(|(_, assignment)| *assignment)
            .collect();
        if project.fenced.union(&requested).count() >= MAX_FENCED
            && !project.fenced.contains(&assignment)
            && !requested.contains(&assignment)
        {
            return self.record(id, fingerprint, Outcome::Refused(Refusal::Capacity));
        }
        self.state.fences.insert(id, (network, assignment));
        self.record(id, fingerprint, Outcome::Refused(Refusal::Held))?;
        self.journal.dispatch()?;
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
            if assignments.contains(&endpoint.spec.assignment) {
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
            self.journal.save(&self.state)?;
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
                    self.state
                        .receipts
                        .get_mut(&pending.id)
                        .ok_or(Error::Journal)?
                        .outcome = Outcome::Refused(Refusal::InvalidTarget);
                    self.journal.save(&self.state)?;
                }
                Ok(Confirmation::Unknown) | Err(_) => {}
            }
        }
        Ok(())
    }

    fn complete(&mut self, project: ProjectId) -> Result<Outcome, Error> {
        let mut pending = self.state.pending.remove(&project).ok_or(Error::Journal)?;
        if matches!(pending.effect, Effect::Detach(..)) {
            pending.committed.held = !matches!(
                self.engine
                    .audit(self.state.root, &pending.committed.installed()),
                Ok(Confirmation::Confirmed)
            );
        }
        self.state.projects.insert(project, pending.committed);
        self.state
            .receipts
            .get_mut(&pending.id)
            .ok_or(Error::Journal)?
            .outcome = pending.success.clone();
        self.journal.save(&self.state)?;
        Ok(pending.success)
    }

    fn plan(
        &self,
        command: &Command,
        identity: Option<TargetIdentity>,
        target: Option<&E::Target>,
        now: Deadline,
    ) -> Result<(Effect, Project, Outcome), Refusal> {
        if let Command::Ensure(network) = command {
            return self.plan_ensure(*network);
        }
        let network = match command {
            Command::Attach(spec) => spec.network,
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
            Command::Attach(spec) => {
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
                if project.fenced.contains(&spec.assignment)
                    || spec
                        .deadline
                        .is_some_and(|deadline| !deadline.valid_at(now))
                {
                    return Err(Refusal::Expired);
                }
                if self.floors.retired_attachments.contains(&spec.attachment)
                    || project.retired.contains(&spec.attachment)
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
                            endpoint.spec.assignment == spec.assignment
                                && (other.network != spec.network
                                    || endpoint.spec.deadline != spec.deadline)
                        })
                    })
                {
                    return Err(Refusal::Conflict);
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
                let address = project
                    .subnet
                    .allocate(project.endpoints.values().map(|endpoint| endpoint.address))
                    .ok_or(Refusal::Capacity)?;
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
                if project.retired.len() >= MAX_FENCED {
                    return Err(Refusal::Capacity);
                }
                project.endpoints.remove(&handle.attachment);
                project.retired.insert(handle.attachment);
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

    fn plan_ensure(&self, network: Network) -> Result<(Effect, Project, Outcome), Refusal> {
        if !self.current(network) {
            return Err(Refusal::Stale);
        }
        if let Some(project) = self.state.projects.get(&network.project) {
            if !project.removed || project.network.generation >= network.generation {
                return Err(Refusal::Stale);
            }
        } else if self.state.projects.len()
            + self
                .state
                .pending
                .keys()
                .filter(|id| !self.state.projects.contains_key(id))
                .count()
            >= MAX_PROJECTS
        {
            return Err(Refusal::Capacity);
        }
        let subnet = self
            .state
            .range
            .plan(
                network.project,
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
                    .map(|project| u32::from(project.subnet.base)),
            )
            .ok_or(Refusal::Capacity)?;
        Ok((
            Effect::Ensure(network, subnet),
            Project {
                network,
                subnet,
                removed: false,
                held: false,
                endpoints: BTreeMap::new(),
                fenced: BTreeSet::new(),
                retired: BTreeSet::new(),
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

#[cfg(test)]
mod tests;
