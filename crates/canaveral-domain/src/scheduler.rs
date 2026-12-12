use crate::{
    Bucket, CapacityLedger, ErrorCode, HostPlatform, HostRole, Node, NodeActor, NodeState,
    Resources, Version,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacementHold {
    pub fenced: bool,
    pub draining: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    #[default]
    General,
    MacosGuest,
    IosSimulator,
    WindowsGuest,
    IsolatedService,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum NodeTenancy {
    #[default]
    Shared,
    Dedicated {
        organisation_id: Uuid,
    },
}

impl NodeTenancy {
    pub(crate) fn permits(self, organisation: Option<Uuid>, workload: WorkloadKind) -> bool {
        match self {
            Self::Shared => workload != WorkloadKind::IosSimulator,
            Self::Dedicated { organisation_id } => organisation == Some(organisation_id),
        }
    }
}

/// A reservation that runs its containers directly on the host, outside an
/// organisation VM. Architecture default A4 allows that only on a node
/// dedicated to the workload's organisation: no shared node ever holds one.
/// Ephemeral placements never run direct containers, since every ephemeral
/// kind maps to a VM, device or browser role.
pub(crate) fn runs_direct(role: HostRole, workload: WorkloadKind) -> bool {
    role == HostRole::Container && workload == WorkloadKind::General
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlacementRequest {
    pub architecture: String,
    pub role: HostRole,
    pub bucket: Bucket,
    pub resources: Resources,
    pub organisation_id: Option<Uuid>,
    pub workload_kind: WorkloadKind,
    pub preemptible: bool,
    #[serde(default)]
    pub failover: bool,
    #[serde(default)]
    pub required_node: Option<Uuid>,
    #[serde(default)]
    pub excluded_nodes: BTreeSet<Uuid>,
}

impl PlacementRequest {
    pub(crate) fn validate(&self) -> Result<(), ErrorCode> {
        if self.architecture.is_empty()
            || self.architecture.len() > 64
            || !self
                .architecture
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            || self.resources == Resources::default()
            || self.resources != self.resources.min_wire_limit()
            || self.excluded_nodes.len() > 64
            || (self.preemptible && self.bucket != Bucket::Ephemeral)
            || (self.workload_kind == WorkloadKind::MacosGuest && self.role != HostRole::Vm)
            || (matches!(
                self.workload_kind,
                WorkloadKind::WindowsGuest | WorkloadKind::IsolatedService
            ) && self.bucket != Bucket::Permanent)
            || (self.workload_kind == WorkloadKind::WindowsGuest && self.role != HostRole::Vm)
            || (self.workload_kind == WorkloadKind::IsolatedService
                && self.role != HostRole::Container)
            || (self.workload_kind == WorkloadKind::IosSimulator
                && self.role != HostRole::MobileDevice)
        {
            return Err(ErrorCode::InvalidRequest);
        }
        crate::ReservationRequest::check_failover_claim(
            self.failover,
            self.bucket,
            self.preemptible,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PlacementNode<'a> {
    pub node: &'a Node,
    pub ledger: &'a CapacityLedger,
}

pub struct PlacementSnapshot<'a> {
    pub request: &'a PlacementRequest,
    pub nodes: &'a [PlacementNode<'a>],
    /// The caller reads the assignment index in the same snapshot as the nodes.
    pub assignment_reserved: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PlacementDecision {
    Place {
        node: NodeActor,
        expected_revision: Version,
        resources: Resources,
        borrowed: Resources,
    },
    Blocked {
        reason: ErrorCode,
        #[serde(skip_serializing_if = "Option::is_none")]
        preemption: Option<Resources>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodePlacementExplanation {
    pub node: NodeActor,
    pub decision: PlacementDecision,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacementExplanation {
    pub decision: PlacementDecision,
    pub nodes: Vec<NodePlacementExplanation>,
}

/// Evaluate capacity once per candidate. Prefer placements that use no
/// failover reserve, then the lowest node UUID in byte order.
pub fn place(snapshot: PlacementSnapshot<'_>) -> PlacementDecision {
    if let Err(reason) = snapshot.request.validate() {
        return PlacementDecision::blocked(reason);
    }
    if snapshot.assignment_reserved {
        return PlacementDecision::blocked(ErrorCode::AssignmentAlreadyReserved);
    }
    summarize(
        snapshot
            .nodes
            .iter()
            .map(|node| explain_node(snapshot.request, *node)),
    )
}

pub(crate) fn summarize(
    nodes: impl Iterator<Item = NodePlacementExplanation>,
) -> PlacementDecision {
    summarize_spread(nodes.map(|node| (node, 0)))
}

/// Choose like [`summarize`], but first prefer the placeable candidate that
/// already holds the fewest replicas of the same service. The count only
/// orders candidates that can already take the replica; it never makes a
/// refused node placeable. Equal counts keep the existing order.
pub(crate) fn summarize_spread(
    nodes: impl Iterator<Item = (NodePlacementExplanation, u16)>,
) -> PlacementDecision {
    let mut best = None;
    let mut blocked = None;
    for (NodePlacementExplanation { node, decision }, held) in nodes {
        match decision {
            PlacementDecision::Place { borrowed, .. } => {
                let key = (held, borrowed != Resources::default(), node);
                if best.is_none_or(|(current, _)| key < current) {
                    best = Some((key, decision));
                }
            }
            PlacementDecision::Blocked { reason, .. } => {
                let key = (std::cmp::Reverse(refusal_depth(reason)), node);
                if blocked.is_none_or(|(current, _)| key < current) {
                    blocked = Some((key, decision));
                }
            }
        }
    }
    best.map(|(_, decision)| decision)
        .or_else(|| blocked.map(|(_, decision)| decision))
        .unwrap_or(PlacementDecision::blocked(ErrorCode::NoEligibleNode))
}

pub(crate) fn explain_node(
    request: &PlacementRequest,
    candidate: PlacementNode<'_>,
) -> NodePlacementExplanation {
    let node = NodeActor {
        node_id: candidate.node.id,
        incarnation: candidate.node.cluster.incarnation,
    };
    let decision = match allocation(request, candidate) {
        Ok(borrowed) => PlacementDecision::Place {
            node,
            expected_revision: candidate.ledger.revision,
            resources: request.resources,
            borrowed,
        },
        Err(refusal) => PlacementDecision::Blocked {
            reason: refusal.reason,
            preemption: refusal.preemption,
        },
    };
    NodePlacementExplanation { node, decision }
}

pub(crate) fn allocation(
    request: &PlacementRequest,
    candidate: PlacementNode<'_>,
) -> Result<Resources, AdmissionRefusal> {
    let PlacementNode { node, ledger } = candidate;
    if request.required_node.is_some_and(|id| id != node.id) {
        return Err(ErrorCode::NodeAffinityMismatch.into());
    }
    if request.excluded_nodes.contains(&node.id) {
        return Err(ErrorCode::NodeExcluded.into());
    }
    if node.inventory.architecture != request.architecture {
        return Err(ErrorCode::ArchitectureMismatch.into());
    }
    let kvm = node
        .inventory
        .virtualisation
        .as_ref()
        .is_some_and(|capability| capability.kvm == Some(true));
    let platform_matches = match request.workload_kind {
        WorkloadKind::General => true,
        WorkloadKind::MacosGuest | WorkloadKind::IosSimulator => {
            node.inventory.platform == HostPlatform::Macos
        }
        WorkloadKind::WindowsGuest => {
            node.inventory.platform == HostPlatform::Linux
                && kvm
                && node.inventory.virtualisation.as_ref().is_some_and(|caps| {
                    caps.windows_uefi == Some(true) && caps.windows_vtpm == Some(true)
                })
        }
        WorkloadKind::IsolatedService => {
            node.cluster.roles.host.contains(&HostRole::Vm)
                && match node.inventory.platform {
                    HostPlatform::Macos => node
                        .inventory
                        .virtualisation
                        .as_ref()
                        .is_some_and(|caps| caps.apple_virtualization == Some(true)),
                    HostPlatform::Linux => kvm,
                }
        }
    };
    if !platform_matches {
        return Err(ErrorCode::PlatformMismatch.into());
    }
    if !node
        .cluster
        .tenancy
        .permits(request.organisation_id, request.workload_kind)
    {
        return Err(ErrorCode::NodeTenancyMismatch.into());
    }
    if node.cluster.state != NodeState::Active {
        return Err(ErrorCode::NodeNotActive.into());
    }
    if node.cluster.placement.fenced {
        return Err(ErrorCode::NodeFenced.into());
    }
    if node.cluster.placement.draining {
        return Err(ErrorCode::NodeDraining.into());
    }
    if !node.cluster.roles.host.contains(&request.role) {
        return Err(ErrorCode::NoRole.into());
    }
    if node.cluster.tenancy == NodeTenancy::Shared
        && runs_direct(request.role, request.workload_kind)
    {
        return Err(ErrorCode::NodeTenancyMismatch.into());
    }

    ledger.check_reservation_limit(request.failover)?;
    let budgets = node.cluster.budgets;
    let capacity = node.inventory.capacity();
    let (permanent, ephemeral, borrowed) = ledger.usage();
    ledger
        .check_totals(budgets, capacity, permanent, ephemeral, borrowed)
        .map_err(|_| ErrorCode::NodeOverCommitted)?;
    if request.workload_kind == WorkloadKind::MacosGuest
        && ledger
            .reservations
            .values()
            .filter(|item| item.workload_kind == WorkloadKind::MacosGuest)
            .take(2)
            .count()
            == 2
    {
        return Err(ErrorCode::MacosGuestLimit.into());
    }
    let capacity = ledger.compute_capacity(capacity);
    let needed = request.resources;
    let free_permanent = budgets.permanent.subtract(permanent)?;
    let free_ephemeral = budgets.ephemeral.subtract(ephemeral)?;
    let charge = match request.bucket {
        Bucket::Permanent if request.failover => {
            let spill = needed.saturating_subtract(free_permanent);
            let remaining_reserve = budgets
                .failover_reserve
                .unwrap_or_default()
                .subtract(borrowed)?;
            if spill.shortage(remaining_reserve).is_some() {
                return Err(ErrorCode::InsufficientFailoverReserve.into());
            }
            let physical_need = permanent.add(ephemeral).add(needed).add(budgets.headroom);
            let shortfall = spill
                .saturating_subtract(free_ephemeral)
                .component_max(physical_need.saturating_subtract(capacity.min_wire_limit()));
            if shortfall != Resources::default()
                && shortfall.shortage(ledger.preemptible_usage()).is_none()
            {
                return Err(AdmissionRefusal {
                    reason: ErrorCode::PreemptionRequired,
                    preemption: Some(shortfall),
                });
            }
            if let Some(reason) = spill.shortage(free_ephemeral) {
                return Err(reason.into());
            }
            spill
        }
        Bucket::Permanent => {
            if let Some(reason) = needed.shortage(free_permanent) {
                return Err(reason.into());
            }
            Resources::default()
        }
        Bucket::Ephemeral => {
            let free = ephemeral_admission_limit(
                request.preemptible,
                free_ephemeral,
                budgets.ephemeral,
                budgets.failover_reserve.unwrap_or_default(),
                || ledger.non_preemptible_usage(),
            );
            if let Some(reason) = needed.shortage(free) {
                return Err(reason.into());
            }
            Resources::default()
        }
    };
    if let Some(reason) = permanent
        .add(ephemeral)
        .add(needed)
        .add(budgets.headroom)
        .shortage(capacity.min_wire_limit())
    {
        return Err(reason.into());
    }
    Ok(charge)
}

impl PlacementDecision {
    pub(crate) fn blocked(reason: ErrorCode) -> Self {
        Self::Blocked {
            reason,
            preemption: None,
        }
    }
}

fn refusal_depth(reason: ErrorCode) -> u8 {
    match reason {
        ErrorCode::NodeAffinityMismatch | ErrorCode::NodeExcluded => 0,
        ErrorCode::ArchitectureMismatch
        | ErrorCode::PlatformMismatch
        | ErrorCode::NodeTenancyMismatch => 1,
        ErrorCode::NodeNotActive | ErrorCode::NodeFenced | ErrorCode::NodeDraining => 2,
        ErrorCode::NoRole => 3,
        _ => 4,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AdmissionRefusal {
    pub reason: ErrorCode,
    pub preemption: Option<Resources>,
}

impl From<ErrorCode> for AdmissionRefusal {
    fn from(reason: ErrorCode) -> Self {
        Self {
            reason,
            preemption: None,
        }
    }
}

/// Only preemptible environments may occupy the failover reserve (owner
/// decision, 10 December 2026). A non-preemptible environment keeps its
/// allocation until its deadline, so admitting it into the reserve could
/// block a failover until then. Non-preemptible usage is capped at the
/// ephemeral budget minus the reserve. Preemptible environments may use any
/// free ephemeral budget, and a failover preempts them to claim the reserve.
fn ephemeral_admission_limit(
    preemptible: bool,
    free: Resources,
    budget: Resources,
    reserve: Resources,
    non_preemptible_usage: impl FnOnce() -> Resources,
) -> Resources {
    if preemptible {
        return free;
    }
    free.component_min(
        budget
            .saturating_subtract(reserve)
            .saturating_subtract(non_preemptible_usage()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spread_count_orders_only_placeable_candidates() {
        let actor = |id: u128| NodeActor {
            node_id: Uuid::from_u128(id),
            incarnation: 1,
        };
        let place = |id, borrowed| NodePlacementExplanation {
            node: actor(id),
            decision: PlacementDecision::Place {
                node: actor(id),
                expected_revision: 1,
                resources: Resources::default(),
                borrowed: Resources {
                    cpu_millicores: borrowed,
                    ..Resources::default()
                },
            },
        };
        let refused = |id| NodePlacementExplanation {
            node: actor(id),
            decision: PlacementDecision::blocked(ErrorCode::NodeTenancyMismatch),
        };
        let winner =
            |nodes: Vec<(NodePlacementExplanation, u16)>| match summarize_spread(nodes.into_iter())
            {
                PlacementDecision::Place { node, .. } => Some(node.node_id.as_u128()),
                PlacementDecision::Blocked { .. } => None,
            };
        // Fewest replicas of the service wins, wherever it is in the order.
        assert_eq!(
            winner(vec![(place(1, 0), 2), (place(2, 0), 1), (place(3, 0), 1)]),
            Some(2)
        );
        assert_eq!(winner(vec![(place(3, 0), 0), (place(1, 0), 1)]), Some(3));
        assert_eq!(winner(vec![(place(1, 0), 1), (place(3, 0), 0)]), Some(3));
        // The count comes before the existing order, including reserve use.
        assert_eq!(winner(vec![(place(1, 0), 1), (place(2, 5), 0)]), Some(2));
        // Equal counts keep the existing order: no reserve first, then id.
        assert_eq!(
            winner(vec![(place(1, 5), 1), (place(3, 0), 1), (place(2, 0), 1)]),
            Some(2)
        );
        // A refused node is never chosen to spread, however empty it is.
        assert_eq!(winner(vec![(refused(1), 0), (place(2, 0), 7)]), Some(2));
        assert_eq!(
            summarize_spread([(refused(1), 0)].into_iter()),
            PlacementDecision::blocked(ErrorCode::NodeTenancyMismatch)
        );
        // Other workloads keep the plain order.
        assert_eq!(
            summarize([place(2, 0), place(1, 0)].into_iter()),
            place(1, 0).decision
        );
    }

    #[test]
    fn only_preemptible_environments_occupy_the_failover_reserve() {
        let cpu = |count| Resources {
            cpu_millicores: count,
            ..Resources::default()
        };
        // Ephemeral budget 100 with a reserve of 40.
        let limit = |preemptible, free, non_preemptible| {
            ephemeral_admission_limit(preemptible, cpu(free), cpu(100), cpu(40), || {
                cpu(non_preemptible)
            })
        };
        assert_eq!(limit(false, 80, 20), cpu(40));
        assert_eq!(limit(false, 40, 60), cpu(0));
        assert_eq!(limit(false, 30, 20), cpu(30));
        assert_eq!(limit(true, 80, 20), cpu(80));
        assert_eq!(limit(true, 40, 60), cpu(40));
    }
}
