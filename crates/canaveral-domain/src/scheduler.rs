use crate::{
    Bucket, CapacityLedger, ErrorCode, HostRole, Node, NodeActor, NodeState, Resources, Version,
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlacementRequest {
    pub architecture: String,
    pub role: HostRole,
    pub bucket: Bucket,
    pub resources: Resources,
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
            || (self.failover && self.bucket != Bucket::Permanent)
        {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(())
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
        return PlacementDecision::Blocked { reason };
    }
    if snapshot.assignment_reserved {
        return PlacementDecision::Blocked {
            reason: ErrorCode::AssignmentAlreadyReserved,
        };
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
    let mut best = None;
    let mut blocked = None;
    for NodePlacementExplanation { node, decision } in nodes {
        match decision {
            PlacementDecision::Place { borrowed, .. } => {
                let key = (borrowed != Resources::default(), node);
                if best.is_none_or(|(current, _)| key < current) {
                    best = Some((key, decision));
                }
            }
            PlacementDecision::Blocked { .. } => {
                if blocked.is_none_or(|(current, _)| node < current) {
                    blocked = Some((node, decision));
                }
            }
        }
    }
    best.map(|(_, decision)| decision)
        .or_else(|| blocked.map(|(_, decision)| decision))
        .unwrap_or(PlacementDecision::Blocked {
            reason: ErrorCode::NoEligibleNode,
        })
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
        Err(reason) => PlacementDecision::Blocked { reason },
    };
    NodePlacementExplanation { node, decision }
}

pub(crate) fn allocation(
    request: &PlacementRequest,
    candidate: PlacementNode<'_>,
) -> Result<Resources, ErrorCode> {
    let PlacementNode { node, ledger } = candidate;
    if request.required_node.is_some_and(|id| id != node.id) {
        return Err(ErrorCode::NodeAffinityMismatch);
    }
    if request.excluded_nodes.contains(&node.id) {
        return Err(ErrorCode::NodeExcluded);
    }
    if node.cluster.state != NodeState::Active {
        return Err(ErrorCode::NodeNotActive);
    }
    if node.cluster.placement.fenced {
        return Err(ErrorCode::NodeFenced);
    }
    if node.cluster.placement.draining {
        return Err(ErrorCode::NodeDraining);
    }
    if node.inventory.architecture != request.architecture {
        return Err(ErrorCode::ArchitectureMismatch);
    }
    if !node.cluster.roles.host.contains(&request.role) {
        return Err(ErrorCode::NoRole);
    }

    let budgets = node.cluster.budgets;
    let capacity = node.inventory.capacity();
    let (permanent, ephemeral, borrowed) = ledger.usage();
    ledger.check_totals(budgets, capacity, permanent, ephemeral, borrowed)?;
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
                return Err(ErrorCode::InsufficientFailoverReserve);
            }
            if let Some(reason) = spill.shortage(free_ephemeral) {
                return Err(reason);
            }
            spill
        }
        Bucket::Permanent => {
            if let Some(reason) = needed.shortage(free_permanent) {
                return Err(reason);
            }
            Resources::default()
        }
        Bucket::Ephemeral => {
            if let Some(reason) = needed.shortage(free_ephemeral) {
                return Err(reason);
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
        return Err(reason);
    }
    Ok(charge)
}
