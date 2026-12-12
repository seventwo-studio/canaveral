use crate::{
    ErrorCode, NodeInventory, NodeTenancy, PlacementHold, Timestamp, Version, WorkloadKind,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
};
use uuid::Uuid;
use x509_parser::parse_x509_certificate;

pub const DEFAULT_JOIN_TTL_SECONDS: u32 = 900;
pub const MIN_JOIN_TTL_SECONDS: u32 = 60;
pub const MAX_JOIN_TTL_SECONDS: u32 = 86_400;
/// Limit on ordinary reservations per node: every reservation that is not a
/// failover claim. Failover claims are exempt and never refused for a slot,
/// so the work of one fencing commit, which clears every reservation and
/// assignment index of the fenced node, is bounded by this number plus the
/// failover claims that fit the node's free permanent budget and failover
/// reserve, not by a fixed count.
pub const MAX_NODE_RESERVATIONS: usize = 1_024;
pub const MAX_API_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeActor {
    pub node_id: Uuid,
    pub incarnation: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    Joining,
    #[default]
    Active,
    Removed,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostRole {
    Vm,
    Container,
    MobileDevice,
    Browser,
    Model,
    Volume,
    Bucket,
    Database,
    Share,
    Ingress,
    Relay,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRoles {
    pub control: bool,
    pub host: BTreeSet<HostRole>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resources {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    pub gpu_memory_bytes: u64,
}

impl Resources {
    fn components(self) -> [u64; 4] {
        [
            self.cpu_millicores,
            self.memory_bytes,
            self.disk_bytes,
            self.gpu_memory_bytes,
        ]
    }

    fn from_components(
        [cpu_millicores, memory_bytes, disk_bytes, gpu_memory_bytes]: [u64; 4],
    ) -> Self {
        Self {
            cpu_millicores,
            memory_bytes,
            disk_bytes,
            gpu_memory_bytes,
        }
    }

    pub(crate) fn add(self, rhs: Self) -> Self {
        let lhs = self.components();
        let rhs = rhs.components();
        Self::from_components(std::array::from_fn(|i| lhs[i].saturating_add(rhs[i])))
    }

    pub(crate) fn shortage(self, limit: Self) -> Option<ErrorCode> {
        self.components()
            .into_iter()
            .zip(limit.components())
            .zip([
                ErrorCode::InsufficientCpu,
                ErrorCode::InsufficientMemory,
                ErrorCode::InsufficientDisk,
                ErrorCode::InsufficientGpuMemory,
            ])
            .find_map(|((needed, available), error)| (needed > available).then_some(error))
    }

    pub(crate) fn component_max(self, other: Self) -> Self {
        let lhs = self.components();
        let rhs = other.components();
        Self::from_components(std::array::from_fn(|i| lhs[i].max(rhs[i])))
    }

    pub(crate) fn component_min(self, other: Self) -> Self {
        let lhs = self.components();
        let rhs = other.components();
        Self::from_components(std::array::from_fn(|i| lhs[i].min(rhs[i])))
    }

    pub(crate) fn saturating_subtract(self, rhs: Self) -> Self {
        let lhs = self.components();
        let rhs = rhs.components();
        Self::from_components(std::array::from_fn(|i| lhs[i].saturating_sub(rhs[i])))
    }

    pub(crate) fn subtract(self, rhs: Self) -> Result<Self, ErrorCode> {
        if rhs.shortage(self).is_some() {
            return Err(ErrorCode::InvalidRequest);
        }
        let lhs = self.components();
        let rhs = rhs.components();
        Ok(Self::from_components(std::array::from_fn(|i| {
            lhs[i] - rhs[i]
        })))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeBudgets {
    pub permanent: Resources,
    pub ephemeral: Resources,
    pub headroom: Resources,
    pub failover_reserve: Option<Resources>,
    #[serde(default, skip_serializing_if = "volume_contribution_disabled")]
    pub volume_bytes: u64,
}

fn volume_contribution_disabled(bytes: &u64) -> bool {
    *bytes == 0
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeUsage {
    pub ledger_revision: Version,
    pub permanent: BucketUsage,
    pub ephemeral: BucketUsage,
    pub headroom: Resources,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BucketUsage {
    pub configured: Resources,
    pub reserved: Resources,
    pub free: Resources,
}

impl BucketUsage {
    fn new(configured: Resources, reserved: Resources) -> Self {
        Self {
            configured,
            reserved,
            free: configured.saturating_subtract(reserved),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JoinMaterial {
    pub installation_id: Uuid,
    pub endpoints: Vec<std::net::SocketAddr>,
    pub authorities: Vec<PublicControlCa>,
}

impl JoinMaterial {
    pub fn from_nodes(installation_id: Uuid, nodes: &[crate::Node]) -> Self {
        let mut endpoints = Vec::new();
        let mut authorities = Vec::new();
        for node in nodes
            .iter()
            .filter(|node| node.cluster.roles.control && node.cluster.state == NodeState::Active)
        {
            let Some(ca) = &node.cluster.control_ca else {
                continue;
            };
            authorities.push(ca.clone());
            for value in &node.cluster.identity.endpoints {
                if let Ok(address) = value.parse::<std::net::SocketAddr>() {
                    if endpoints.len() < 16
                        && address.port() != 0
                        && !address.ip().is_unspecified()
                        && !endpoints.contains(&address)
                    {
                        endpoints.push(address);
                    }
                }
            }
        }
        Self {
            installation_id,
            endpoints,
            authorities,
        }
    }
}

impl NodeBudgets {
    pub fn validate(self, capacity: Resources) -> Result<(), ErrorCode> {
        if self.volume_bytes > capacity.disk_bytes.min(MAX_API_INTEGER) {
            return Err(ErrorCode::BudgetDiskExceeded);
        }
        if self
            .failover_reserve
            .unwrap_or_default()
            .shortage(self.ephemeral)
            .is_some()
        {
            return Err(ErrorCode::InvalidFailoverReserve);
        }
        let total = self.permanent.add(self.ephemeral).add(self.headroom);
        total
            .shortage(capacity.min_wire_limit())
            .map_or(Ok(()), |code| {
                Err(match code {
                    ErrorCode::InsufficientCpu => ErrorCode::BudgetCpuExceeded,
                    ErrorCode::InsufficientMemory => ErrorCode::BudgetMemoryExceeded,
                    ErrorCode::InsufficientDisk => ErrorCode::BudgetDiskExceeded,
                    _ => ErrorCode::BudgetGpuMemoryExceeded,
                })
            })
    }
}

impl Resources {
    pub(crate) fn min_wire_limit(self) -> Self {
        Self::from_components(self.components().map(|value| value.min(MAX_API_INTEGER)))
    }
}

impl NodeInventory {
    pub fn capacity(&self) -> Resources {
        Resources {
            cpu_millicores: u64::from(self.logical_cpus) * 1_000,
            memory_bytes: self.memory_bytes,
            disk_bytes: self.disk.as_ref().map_or(0, |disk| disk.total_bytes),
            gpu_memory_bytes: self.gpu_memory_bytes.unwrap_or_default(),
        }
    }
}

/// A public X.509 CA certificate. Its wire form carries standard base64 DER
/// and the lowercase hexadecimal SHA-256 fingerprint of that DER.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "ControlCaWire")]
pub struct PublicControlCa {
    fingerprint: String,
    certificate: String,
    #[serde(skip)]
    public_key_hash: [u8; 32],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlCaWire {
    fingerprint: String,
    certificate: String,
}

impl TryFrom<ControlCaWire> for PublicControlCa {
    type Error = &'static str;

    fn try_from(wire: ControlCaWire) -> Result<Self, Self::Error> {
        let ca =
            Self::from_base64(&wire.certificate).map_err(|_| "invalid public CA certificate")?;
        if wire.fingerprint != ca.fingerprint {
            return Err("public CA fingerprint mismatch");
        }
        Ok(ca)
    }
}

impl PublicControlCa {
    pub fn from_der(certificate: &[u8]) -> Result<Self, ErrorCode> {
        Self::from_base64(&STANDARD.encode(certificate))
    }

    pub fn from_base64(certificate: &str) -> Result<Self, ErrorCode> {
        const MAX_DER_BYTES: usize = 16_384;
        if certificate.len() > MAX_DER_BYTES.div_ceil(3) * 4 {
            return Err(ErrorCode::InvalidRequest);
        }
        let der = STANDARD
            .decode(certificate)
            .map_err(|_| ErrorCode::InvalidRequest)?;
        if der.len() > MAX_DER_BYTES {
            return Err(ErrorCode::InvalidRequest);
        }
        let (remaining, parsed) =
            parse_x509_certificate(&der).map_err(|_| ErrorCode::InvalidRequest)?;
        let constraints = parsed
            .basic_constraints()
            .map_err(|_| ErrorCode::InvalidRequest)?;
        let usage = parsed.key_usage().map_err(|_| ErrorCode::InvalidRequest)?;
        if !remaining.is_empty()
            || !constraints.is_some_and(|ext| ext.value.ca)
            || usage.is_some_and(|ext| !ext.value.key_cert_sign())
        {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(Self {
            fingerprint: format!("{:x}", Sha256::digest(&der)),
            certificate: STANDARD.encode(&der),
            public_key_hash: Sha256::digest(&parsed.public_key().subject_public_key.data).into(),
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn certificate(&self) -> &str {
        &self.certificate
    }

    pub fn certificate_der(&self) -> Vec<u8> {
        STANDARD
            .decode(&self.certificate)
            .expect("validated public certificate")
    }

    /// Compare issuing keys even if a CA certificate was reissued.
    pub fn shares_key_with(&self, other: &Self) -> bool {
        self.public_key_hash == other.public_key_hash
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlCaIssuer {
    pub node_id: Uuid,
    pub ca_fingerprint: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicNodeIdentity {
    pub certificate_fingerprint: Option<String>,
    pub certificate_issuer: Option<ControlCaIssuer>,
    pub mesh_public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolment_public_key: Option<String>,
    pub endpoints: Vec<String>,
    pub revision: Version,
}

pub const MESH_ENDPOINT_PREFIX: &str = "wg://";

pub fn valid_mesh_endpoint(endpoint: SocketAddr) -> bool {
    let ip = endpoint.ip();
    endpoint.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_loopback()
        && !matches!(ip, IpAddr::V4(ip) if ip.is_broadcast() || ip.is_link_local())
        && !matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local() || ip.to_ipv4_mapped().is_some())
}

impl PublicNodeIdentity {
    /// Mesh publication uses exactly one tagged endpoint and a WireGuard key.
    pub fn mesh_endpoint(&self) -> Option<SocketAddr> {
        let mut endpoints = self
            .endpoints
            .iter()
            .filter_map(|value| value.strip_prefix(MESH_ENDPOINT_PREFIX));
        let endpoint = endpoints
            .next()?
            .parse()
            .ok()
            .filter(|&address| valid_mesh_endpoint(address))?;
        if endpoints.next().is_some() {
            return None;
        }
        let key: [u8; 32] = STANDARD
            .decode(&self.mesh_public_key)
            .ok()?
            .try_into()
            .ok()?;
        (key != [0; 32]).then_some(endpoint)
    }

    pub(crate) fn unchanged_non_mesh_endpoints(&self, before: &Self) -> bool {
        let is_non_mesh = |endpoint: &&String| !endpoint.starts_with(MESH_ENDPOINT_PREFIX);
        self.endpoints
            .iter()
            .filter(is_non_mesh)
            .eq(before.endpoints.iter().filter(is_non_mesh))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeCluster {
    pub state: NodeState,
    pub incarnation: u64,
    pub roles: NodeRoles,
    pub budgets: NodeBudgets,
    pub identity: PublicNodeIdentity,
    pub control_ca: Option<PublicControlCa>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_set_confirmation: Option<ControlSetConfirmation>,
    pub joined_at: Timestamp,
    pub updated_at: Timestamp,
    pub ledger_revision: Version,
    pub over_committed: bool,
    pub placement: PlacementHold,
    pub tenancy: NodeTenancy,
}

impl Default for NodeCluster {
    fn default() -> Self {
        Self {
            state: NodeState::Active,
            incarnation: 1,
            roles: NodeRoles {
                control: true,
                host: [HostRole::Vm].into_iter().collect(),
            },
            budgets: NodeBudgets::default(),
            identity: PublicNodeIdentity::default(),
            control_ca: None,
            control_set_confirmation: None,
            joined_at: 0,
            updated_at: 0,
            ledger_revision: 1,
            over_committed: false,
            placement: PlacementHold::default(),
            tenancy: NodeTenancy::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlSetConfirmation {
    pub epoch: u64,
    pub term: u64,
    pub index: u64,
    pub leader: Uuid,
    pub voter_sets: Vec<BTreeSet<Uuid>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeDefaults {
    pub roles: NodeRoles,
    pub budgets: NodeBudgets,
    pub version: Version,
}

impl Default for NodeDefaults {
    fn default() -> Self {
        Self {
            roles: NodeRoles::default(),
            budgets: NodeBudgets::default(),
            version: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinTokenState {
    Available,
    Used,
    Expired,
    Revoked,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinToken {
    pub id: Uuid,
    pub name: Option<String>,
    pub roles: Option<NodeRoles>,
    pub state: JoinTokenState,
    pub used_by: Option<Uuid>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub version: Version,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    Permanent,
    Ephemeral,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationRequest {
    pub workload_id: Uuid,
    pub organisation_id: Option<Uuid>,
    pub workload_kind: WorkloadKind,
    pub preemptible: bool,
    pub bucket: Bucket,
    pub architecture: String,
    pub role: HostRole,
    pub resources: Resources,
    /// Explicit portion of a permanent reservation charged to the ephemeral reserve.
    pub borrowed: Resources,
    /// Stored provenance: the reservation is a failover claim admitted by a
    /// committed `Assign`. Only a non-preemptible permanent reservation can be
    /// one, and only a failover claim may borrow from the reserve; see
    /// [`Self::check_shape`]. Counting against [`MAX_NODE_RESERVATIONS`]
    /// reads this field, never a caller's argument.
    pub failover: bool,
}

impl ReservationRequest {
    /// The one rule for what may be a failover claim, shared by placement
    /// requests, direct admission and snapshot install.
    pub(crate) fn check_failover_claim(
        failover: bool,
        bucket: Bucket,
        preemptible: bool,
    ) -> Result<(), ErrorCode> {
        if failover && (bucket != Bucket::Permanent || preemptible) {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(())
    }

    /// Checks a stored or proposed reservation's shape: a failover claim is
    /// permanent and non-preemptible, only a failover claim borrows, and
    /// the borrowed part fits the reservation.
    pub fn check_shape(&self) -> Result<(), ErrorCode> {
        Self::check_failover_claim(self.failover, self.bucket, self.preemptible)?;
        if (self.preemptible && self.bucket != Bucket::Ephemeral)
            || (!self.failover && self.borrowed != Resources::default())
            || self.resources == Resources::default()
            || self.borrowed.shortage(self.resources).is_some()
        {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityLedger {
    pub revision: Version,
    pub reservations: BTreeMap<Uuid, ReservationRequest>,
    pub volume_copies: BTreeMap<Uuid, u64>,
}

impl Default for CapacityLedger {
    fn default() -> Self {
        Self {
            revision: 1,
            reservations: BTreeMap::new(),
            volume_copies: BTreeMap::new(),
        }
    }
}

impl CapacityLedger {
    pub(crate) fn volume_bytes(&self) -> u64 {
        self.volume_copies
            .values()
            .fold(0u64, |total, bytes| total.saturating_add(*bytes))
    }

    pub(crate) fn compute_capacity(&self, mut capacity: Resources) -> Resources {
        capacity.disk_bytes = capacity.disk_bytes.saturating_sub(self.volume_bytes());
        capacity
    }

    pub fn usage_summary(&self, budgets: NodeBudgets) -> NodeUsage {
        let (permanent, ephemeral, _) = self.usage();
        NodeUsage {
            ledger_revision: self.revision,
            permanent: BucketUsage::new(budgets.permanent, permanent),
            ephemeral: BucketUsage::new(budgets.ephemeral, ephemeral),
            headroom: budgets.headroom,
        }
    }

    /// Returns permanent, ephemeral and borrowed usage. A failover claim's
    /// borrowed part counts as ephemeral until that reservation is released.
    /// This is the one place that decides it: whether borrowed reserve should
    /// be reclassified as permanent capacity before release is still open.
    pub fn usage(&self) -> (Resources, Resources, Resources) {
        self.reservations.values().fold(
            (
                Resources::default(),
                Resources::default(),
                Resources::default(),
            ),
            |(permanent, ephemeral, borrowed), item| match item.bucket {
                Bucket::Permanent => (
                    permanent.add(
                        item.resources
                            .subtract(item.borrowed)
                            .expect("validated allocation"),
                    ),
                    ephemeral.add(item.borrowed),
                    borrowed.add(item.borrowed),
                ),
                Bucket::Ephemeral => (permanent, ephemeral.add(item.resources), borrowed),
            },
        )
    }

    pub(crate) fn preemptible_usage(&self) -> Resources {
        self.reservations
            .values()
            .filter(|item| item.bucket == Bucket::Ephemeral && item.preemptible)
            .fold(Resources::default(), |total, item| {
                total.add(item.resources)
            })
    }

    pub(crate) fn non_preemptible_usage(&self) -> Resources {
        self.reservations
            .values()
            .filter(|item| item.bucket == Bucket::Ephemeral && !item.preemptible)
            .fold(Resources::default(), |total, item| {
                total.add(item.resources)
            })
    }

    /// Only preemptible environments may occupy the failover reserve (owner
    /// decision, 10 December 2026). In every resource dimension, non-preemptible
    /// ephemeral usage must stay within the ephemeral budget minus the reserve,
    /// so no non-preemptible environment holds reserve capacity that a
    /// failover claim needs; at worst the claim preempts preemptible ones.
    /// Unlike other budget reductions, a budget change that breaks this is
    /// refused rather than left
    /// over-committed, because non-preemptible usage only shrinks at deadlines.
    pub fn check_reserve_cap(&self, budgets: NodeBudgets) -> Result<(), ErrorCode> {
        let cap = budgets
            .ephemeral
            .saturating_subtract(budgets.failover_reserve.unwrap_or_default());
        match self.non_preemptible_usage().shortage(cap) {
            Some(_) => Err(ErrorCode::FailoverReserveOccupied),
            None => Ok(()),
        }
    }

    fn check_usage(&self, budgets: NodeBudgets, capacity: Resources) -> Result<(), ErrorCode> {
        let (permanent, ephemeral, borrowed) = self.usage();
        self.check_totals(budgets, capacity, permanent, ephemeral, borrowed)
    }

    pub(crate) fn check_totals(
        &self,
        budgets: NodeBudgets,
        capacity: Resources,
        permanent: Resources,
        ephemeral: Resources,
        borrowed: Resources,
    ) -> Result<(), ErrorCode> {
        if self.volume_bytes() > budgets.volume_bytes.min(capacity.disk_bytes) {
            return Err(ErrorCode::VolumeContribution);
        }
        let capacity = self.compute_capacity(capacity);
        if borrowed
            .shortage(budgets.failover_reserve.unwrap_or_default())
            .is_some()
        {
            return Err(ErrorCode::InsufficientFailoverReserve);
        }
        self.check_reserve_cap(budgets)?;
        permanent
            .shortage(budgets.permanent)
            .or_else(|| ephemeral.shortage(budgets.ephemeral))
            .or_else(|| {
                permanent
                    .add(ephemeral)
                    .add(budgets.headroom)
                    .shortage(capacity.min_wire_limit())
            })
            .map_or(Ok(()), Err)
    }

    pub fn over_committed(&self, budgets: NodeBudgets, capacity: Resources) -> bool {
        self.check_usage(budgets, capacity).is_err()
    }

    /// Reservations that are not failover claims, by stored provenance.
    pub fn ordinary_reservations(&self) -> usize {
        self.reservations
            .values()
            .filter(|item| !item.failover)
            .count()
    }

    /// Owner decision, 10 December 2026: a failover claim is never refused
    /// for lack of a slot. Every other reservation, preemptible or not,
    /// stops at [`MAX_NODE_RESERVATIONS`] ordinary reservations; failover
    /// claims on the node do not count toward that.
    pub(crate) fn check_reservation_limit(&self, failover: bool) -> Result<(), ErrorCode> {
        if !failover && self.ordinary_reservations() >= MAX_NODE_RESERVATIONS {
            return Err(ErrorCode::ReservationLimitExceeded);
        }
        Ok(())
    }

    /// Only the committed `Assign` admits through here. `request.failover`
    /// is checked against the claim rule in [`ReservationRequest::check_shape`]
    /// before it can exempt the request from the reservation limit.
    pub(crate) fn reserve(
        &mut self,
        node: &crate::Node,
        expected_revision: Version,
        request: ReservationRequest,
    ) -> Result<(), ErrorCode> {
        if self.revision != expected_revision {
            return Err(ErrorCode::VersionConflict);
        }
        if node.cluster.state != NodeState::Active {
            return Err(ErrorCode::NodeNotActive);
        }
        if self.reservations.contains_key(&request.workload_id) {
            return Err(ErrorCode::AlreadyExists);
        }
        request.check_shape()?;
        self.check_reservation_limit(request.failover)?;
        if request.architecture != node.inventory.architecture {
            return Err(ErrorCode::ArchitectureMismatch);
        }
        if !node.cluster.roles.host.contains(&request.role) {
            return Err(ErrorCode::NoRole);
        }
        let revision = self.revision.checked_add(1).ok_or(ErrorCode::Internal)?;
        let workload_id = request.workload_id;
        self.reservations.insert(workload_id, request);
        if let Err(error) = self.check_usage(node.cluster.budgets, node.inventory.capacity()) {
            self.reservations.remove(&workload_id);
            return Err(error);
        }
        self.revision = revision;
        Ok(())
    }

    pub fn release(
        &mut self,
        workload_id: Uuid,
        expected_revision: Version,
    ) -> Result<(), ErrorCode> {
        if self.revision != expected_revision {
            return Err(ErrorCode::VersionConflict);
        }
        if self.reservations.contains_key(&workload_id) {
            let revision = self.revision.checked_add(1).ok_or(ErrorCode::Internal)?;
            self.reservations.remove(&workload_id);
            self.revision = revision;
        }
        Ok(())
    }
}
