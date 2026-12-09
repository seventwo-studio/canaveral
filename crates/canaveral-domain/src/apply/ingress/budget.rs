use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// An allocation stays reserved for its last issued grant, even when a node
/// disappears from the desired layout.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressBudget {
    pub nodes: Vec<NodeActor>,
    pub limit: u16,
    pub expires_at: Timestamp,
}

impl IngressBudget {
    fn share(&self, node: NodeActor) -> Option<u16> {
        let index = self.nodes.binary_search(&node).ok()?;
        let count = u16::try_from(self.nodes.len()).ok()?;
        let each = self.limit / count;
        Some(each + if index == 0 { self.limit % count } else { 0 })
    }
}

/// All routes in the project use the same split. A withdrawal or limit
/// change stops extending the old layout. New grants wait out its deadline.
pub(super) fn shares(
    reader: &impl Reader,
    node: NodeActor,
    projects: impl Iterator<Item = ProjectScope>,
    limit: u16,
    clock: Timestamp,
    expires_at: Timestamp,
    plan: &mut Plan,
) -> Decision<BTreeMap<ProjectScope, u16>> {
    let mut shares = BTreeMap::new();
    for project in projects.collect::<BTreeSet<_>>() {
        let nodes = participants(reader, project)?;
        let key = RecordKey::IngressBudget(project);
        let mut budget = match reader.get(&key)? {
            Some(Record::IngressBudget(current)) if clock < current.expires_at => {
                if current.limit != limit || current.nodes != nodes {
                    continue;
                }
                current
            }
            Some(Record::IngressBudget(_)) | None => IngressBudget {
                nodes,
                limit,
                expires_at,
            },
            _ => return Err(StoreError::Corrupt.into()),
        };
        if let Some(share) = budget.share(node) {
            shares.insert(project, share);
            budget.expires_at = budget.expires_at.max(expires_at);
            plan.put(key, Record::IngressBudget(budget));
        }
    }
    Ok(shares)
}

fn participants(reader: &impl Reader, project: ProjectScope) -> Decision<Vec<NodeActor>> {
    let mut nodes = BTreeSet::new();
    let mut unavailable = BTreeSet::new();
    let mut fences = BTreeMap::new();
    for route in routes(
        reader,
        &RecordKey::IngressProject(project),
        MAX_INGRESS_ROUTES_PER_PROJECT,
    )? {
        let claim = claim(reader, route)?.ok_or(StoreError::Corrupt)?;
        if claim.withdrawal_reason.is_some() {
            continue;
        }
        for attachment in claim
            .attachments
            .iter()
            .filter(|attachment| !attachment.withdrawn)
        {
            let node = attachment.node;
            if nodes.contains(&node) || unavailable.contains(&node) {
                continue;
            }
            let fence = if let Some(&fence) = fences.get(&node) {
                fence
            } else {
                let fence = match reader.get(&RecordKey::IngressFence(node))? {
                    Some(Record::ExecutionRevision(fence)) => fence,
                    None => 0,
                    _ => return Err(StoreError::Corrupt.into()),
                };
                fences.insert(node, fence);
                fence
            };
            if claim.generation <= fence {
                continue;
            }
            if matches!(object_resource(reader, obj(Collection::Nodes, node.node_id))?,
                Some(Resource::Node(host)) if actor(&host) == node && eligible(&host, project))
            {
                nodes.insert(node);
            } else {
                unavailable.insert(node);
            }
        }
    }
    Ok(nodes.into_iter().collect())
}

pub(in crate::apply) fn cleanup(plan: &mut Plan, project: ProjectScope) {
    // Deleting requires deleting all routes first. Exact withdrawals have
    // already released every listener that could use this budget.
    plan.put(RecordKey::IngressBudget(project), Record::Pruned);
}

pub(super) fn transitioning(reader: &impl Reader, project: ProjectScope) -> Decision<bool> {
    let Some(Record::IngressBudget(budget)) = reader.get(&RecordKey::IngressBudget(project))?
    else {
        return Ok(false);
    };
    Ok(maintenance::clock(reader)?.at < budget.expires_at
        && (budget.limit != limits(reader)?.project_connections
            || budget.nodes != participants(reader, project)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_share_division_is_deterministic_and_conserves_capacity() {
        let node = |i| NodeActor {
            node_id: Uuid::from_u128(i),
            incarnation: 1,
        };
        let mut budget = IngressBudget {
            nodes: vec![node(1), node(2), node(9)],
            limit: 1024,
            expires_at: 20,
        };
        assert_eq!(budget.share(node(1)), Some(342));
        assert_eq!(budget.share(node(2)), Some(341));
        assert_eq!(budget.share(node(9)), Some(341));
        assert_eq!(budget.share(node(3)), None);
        budget.nodes = vec![node(9)];
        assert_eq!(budget.share(node(9)), Some(1024));
    }
}
