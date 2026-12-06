use crate::{ErrorCode, NodeInventory, Timestamp, Version};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub const DEFAULT_JOIN_TTL_SECONDS: u32 = 900;
pub const MIN_JOIN_TTL_SECONDS: u32 = 60;
pub const MAX_JOIN_TTL_SECONDS: u32 = 86_400;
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

    fn add(self, rhs: Self) -> Self {
        let lhs = self.components();
        let rhs = rhs.components();
        Self::from_components(std::array::from_fn(|i| lhs[i].saturating_add(rhs[i])))
    }

    fn shortage(self, limit: Self) -> Option<ErrorCode> {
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

    fn subtract(self, rhs: Self) -> Result<Self, ErrorCode> {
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
}

impl NodeBudgets {
    pub fn validate(self, capacity: Resources) -> Result<(), ErrorCode> {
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
    fn min_wire_limit(self) -> Self {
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

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicNodeIdentity {
    pub certificate_fingerprint: Option<String>,
    pub mesh_public_key: String,
    pub endpoints: Vec<String>,
    pub revision: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeCluster {
    pub state: NodeState,
    pub incarnation: u64,
    pub roles: NodeRoles,
    pub budgets: NodeBudgets,
    pub identity: PublicNodeIdentity,
    pub joined_at: Timestamp,
    pub updated_at: Timestamp,
    pub ledger_revision: Version,
    pub over_committed: bool,
}

impl Default for NodeCluster {
    fn default() -> Self {
        Self {
            state: NodeState::Active,
            incarnation: 1,
            roles: NodeRoles {
                control: true,
                host: BTreeSet::new(),
            },
            budgets: NodeBudgets::default(),
            identity: PublicNodeIdentity::default(),
            joined_at: 0,
            updated_at: 0,
            ledger_revision: 1,
            over_committed: false,
        }
    }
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
    pub bucket: Bucket,
    pub architecture: String,
    pub role: HostRole,
    pub resources: Resources,
    /// Explicit portion of a permanent reservation charged to the ephemeral reserve.
    pub borrowed: Resources,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityLedger {
    pub revision: Version,
    pub reservations: BTreeMap<Uuid, ReservationRequest>,
}

impl Default for CapacityLedger {
    fn default() -> Self {
        Self {
            revision: 1,
            reservations: BTreeMap::new(),
        }
    }
}

impl CapacityLedger {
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

    fn check_usage(&self, budgets: NodeBudgets, capacity: Resources) -> Result<(), ErrorCode> {
        let (permanent, ephemeral, borrowed) = self.usage();
        if borrowed
            .shortage(budgets.failover_reserve.unwrap_or_default())
            .is_some()
        {
            return Err(ErrorCode::InsufficientFailoverReserve);
        }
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

    pub fn reserve(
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
        if request.architecture != node.inventory.architecture {
            return Err(ErrorCode::ArchitectureMismatch);
        }
        if !node.cluster.roles.host.contains(&request.role) {
            return Err(ErrorCode::NoRole);
        }
        if (request.bucket == Bucket::Ephemeral && request.borrowed != Resources::default())
            || request.resources == Resources::default()
            || request.borrowed.shortage(request.resources).is_some()
        {
            return Err(ErrorCode::InvalidRequest);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiskInventory, HostPlatform, Node};

    #[test]
    fn ledger_invariants_hold_under_mixed_updates() {
        let amount = |value| Resources {
            cpu_millicores: value,
            memory_bytes: value,
            disk_bytes: value,
            gpu_memory_bytes: value,
        };
        let mut accepted = 0;
        let mut removed = 0;
        let mut over_committed = 0;
        for seed in 0_u64..64 {
            let mut rng = seed;
            let mut ledger = CapacityLedger::default();
            let mut node = Node {
                id: Uuid::nil(),
                name: "test node".into(),
                created_at: 1,
                version: 1,
                inventory: NodeInventory {
                    platform: HostPlatform::Linux,
                    architecture: "aarch64".into(),
                    logical_cpus: 1,
                    memory_bytes: 1000,
                    gpu_memory_bytes: Some(1000),
                    reported_at: 1,
                    disk: Some(DiskInventory {
                        total_bytes: 1000,
                        available_bytes: 1000,
                    }),
                    os_name: None,
                    os_version: None,
                    virtualisation: None,
                    health: None,
                },
                cluster: Box::new(NodeCluster {
                    roles: NodeRoles {
                        control: false,
                        host: [HostRole::Vm].into_iter().collect(),
                    },
                    budgets: NodeBudgets {
                        permanent: amount(300),
                        ephemeral: amount(500),
                        headroom: amount(200),
                        failover_reserve: Some(amount(150)),
                    },
                    ..NodeCluster::default()
                }),
            };
            for _ in 0..512 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                let before = ledger.clone();
                let id = Uuid::from_u128(u128::from((rng >> 28) % 24));
                let revision = ledger.revision;
                match rng >> 60 {
                    0..=7 => {
                        let bucket = if rng & 1 == 0 {
                            Bucket::Permanent
                        } else {
                            Bucket::Ephemeral
                        };
                        let requested = (rng >> 12) % 101 + 1;
                        let borrowed = if bucket == Bucket::Permanent && rng & 2 == 0 {
                            requested / 2
                        } else {
                            0
                        };
                        let result = ledger.reserve(
                            &node,
                            revision,
                            ReservationRequest {
                                workload_id: id,
                                bucket,
                                architecture: "aarch64".into(),
                                role: HostRole::Vm,
                                resources: amount(requested),
                                borrowed: amount(borrowed),
                            },
                        );
                        if result.is_ok() {
                            accepted += 1;
                            assert_eq!(node.cluster.state, NodeState::Active);
                            assert!(!ledger
                                .over_committed(node.cluster.budgets, node.inventory.capacity()));
                            assert_eq!(ledger.reservations.len(), before.reservations.len() + 1);
                        } else {
                            assert_eq!(ledger, before);
                        }
                    }
                    8..=12 => {
                        let absent = !before.reservations.contains_key(&id);
                        ledger.release(id, revision).unwrap();
                        assert_eq!(
                            ledger.reservations.len() + usize::from(!absent),
                            before.reservations.len()
                        );
                    }
                    13..=14 => {
                        node.cluster.budgets.permanent = amount((rng >> 9) % 301);
                        node.cluster
                            .budgets
                            .validate(node.inventory.capacity())
                            .unwrap();
                        assert_eq!(ledger, before);
                    }
                    _ => {
                        // Model removal only after the ledger empties. A new
                        // incarnation can then admit fresh allocations.
                        if ledger.reservations.is_empty() {
                            node.cluster.state = if node.cluster.state == NodeState::Removed {
                                NodeState::Active
                            } else {
                                removed += 1;
                                NodeState::Removed
                            };
                        }
                    }
                }
                let (permanent, ephemeral, borrowed) = ledger.usage();
                let (want_perm, want_eph, want_borrow) =
                    ledger
                        .reservations
                        .values()
                        .fold((0, 0, 0), |(p, e, b), request| {
                            let cpu = request.resources.cpu_millicores;
                            let borrow = request.borrowed.cpu_millicores;
                            match request.bucket {
                                Bucket::Permanent => (p + cpu - borrow, e + borrow, b + borrow),
                                Bucket::Ephemeral => (p, e + cpu, b),
                            }
                        });
                assert_eq!(
                    (permanent, ephemeral, borrowed),
                    (amount(want_perm), amount(want_eph), amount(want_borrow))
                );
                assert!(want_perm + want_eph <= 800);
                assert!(want_eph <= 500 && want_borrow <= 150);
                assert_eq!(
                    ledger.over_committed(node.cluster.budgets, node.inventory.capacity()),
                    want_perm > node.cluster.budgets.permanent.cpu_millicores
                );
                if want_perm > node.cluster.budgets.permanent.cpu_millicores {
                    over_committed += 1;
                }
            }
        }
        assert!(accepted > 0 && removed > 0 && over_committed > 0);
    }
}
