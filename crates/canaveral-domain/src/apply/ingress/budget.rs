use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// The original layout stays reserved up to its last full grant. Reduced
/// continuation grants are tracked separately and never renew that layout.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressBudget {
    pub nodes: Vec<NodeActor>,
    pub limit: u16,
    pub expires_at: Timestamp,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    continuations: Vec<Continuation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Continuation {
    node: NodeActor,
    share: u16,
    expires_at: Timestamp,
}

impl IngressBudget {
    fn new(nodes: Vec<NodeActor>, limit: u16, expires_at: Timestamp) -> Self {
        Self {
            nodes,
            limit,
            expires_at,
            continuations: Vec::new(),
        }
    }

    fn share(&self, node: NodeActor) -> Option<u16> {
        share(&self.nodes, self.limit, node)
    }

    fn can_install(&self, desired: &[NodeActor], limit: u16, clock: Timestamp) -> bool {
        clock >= self.expires_at
            && self.continuations.iter().all(|grant| {
                grant.expires_at <= clock
                    || grant.share <= share(desired, limit, grant.node).unwrap_or_default()
            })
    }

    fn grant(
        &mut self,
        desired: Vec<NodeActor>,
        limit: u16,
        node: NodeActor,
        clock: Timestamp,
        expires_at: Timestamp,
    ) -> Option<u16> {
        self.continuations.retain(|grant| clock < grant.expires_at);
        if self.nodes == desired && self.limit == limit {
            // Every continuation was at most its original share.
            self.expires_at = self.expires_at.max(expires_at).max(
                self.continuations
                    .iter()
                    .map(|grant| grant.expires_at)
                    .max()
                    .unwrap_or_default(),
            );
            self.continuations.clear();
            return self.share(node);
        }
        if self.can_install(&desired, limit, clock) {
            let carry = self
                .continuations
                .iter()
                .map(|grant| grant.expires_at)
                .max()
                .unwrap_or_default();
            *self = Self::new(desired, limit, expires_at.max(carry));
            return self.share(node);
        }

        // A removed holder may still be partitioned. Clamp every continuation
        // to what that exact holder already had, even across repeated changes.
        let held = if clock < self.expires_at {
            self.share(node)
        } else {
            self.continuations
                .iter()
                .filter(|grant| grant.node == node)
                .map(|grant| grant.share)
                .max()
        }?;
        let amount = held.min(share(&desired, limit, node)?);
        if amount > 0 {
            // One entry per holder and committed second suffices. A smaller
            // grant at a later second cannot prolong a larger old share.
            if let Some(grant) = self
                .continuations
                .iter_mut()
                .find(|grant| grant.node == node && grant.expires_at == expires_at)
            {
                grant.share = grant.share.max(amount);
            } else {
                self.continuations.push(Continuation {
                    node,
                    share: amount,
                    expires_at,
                });
            }
        }
        Some(amount)
    }
}

fn share(nodes: &[NodeActor], limit: u16, node: NodeActor) -> Option<u16> {
    let index = nodes.binary_search(&node).ok()?;
    let count = u16::try_from(nodes.len()).ok()?;
    let each = limit / count;
    Some(each + if index == 0 { limit % count } else { 0 })
}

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
        let nodes = participants(reader, project, clock)?;
        let key = RecordKey::IngressBudget(project);
        let mut budget = match reader.get(&key)? {
            Some(Record::IngressBudget(current)) => current,
            None => IngressBudget::new(nodes.clone(), limit, expires_at),
            _ => return Err(StoreError::Corrupt.into()),
        };
        if let Some(amount) = budget.grant(nodes, limit, node, clock, expires_at) {
            shares.insert(project, amount);
            plan.put(key, Record::IngressBudget(budget));
        }
    }
    Ok(shares)
}

fn participants(
    reader: &impl Reader,
    project: ProjectScope,
    clock: Timestamp,
) -> Decision<Vec<NodeActor>> {
    let mut nodes: BTreeSet<_> = hostname::https::participants(reader, project, clock)?
        .into_iter()
        .collect();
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
            .filter(|attachment| !attachment.withdrawn && !attachment.withdrawal_requested)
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
    let limit = limits(reader)?.project_connections;
    let clock = maintenance::clock(reader)?.at;
    let desired = participants(reader, project, clock)?;
    Ok((budget.limit != limit || budget.nodes != desired)
        && !budget.can_install(&desired, limit, clock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_ingress_shares_conserve_capacity_across_layout_and_cap_changes() {
        let node = |i| NodeActor {
            node_id: Uuid::from_u128(i),
            incarnation: 1,
        };
        let a = node(1);
        let b = node(2);
        let c = node(3);
        for (desired, cap, first, second, next) in [
            (vec![a, b, c], 120, Some(40), Some(40), Some(40)),
            (vec![a], 120, Some(60), None, None),
            (vec![a, b], 160, Some(60), Some(60), None),
            (vec![a, b], 80, Some(40), Some(40), None),
        ] {
            let old_limit = 120;
            let old_expires = 35;
            let mut budget = IngressBudget::new(vec![a, b], old_limit, old_expires);
            for (actor, expected) in [(a, first), (b, second), (c, None)] {
                let got = budget.grant(desired.clone(), cap, actor, 10, 45);
                assert_eq!(got, expected);
                assert_eq!(budget.expires_at, old_expires);
                assert!(got.unwrap_or_default() <= budget.share(actor).unwrap_or_default());
            }
            // Both old holders can use their last full grant until expiry.
            assert_eq!(
                budget.share(a).unwrap() + budget.share(b).unwrap(),
                old_limit
            );
            for (actor, expected) in [
                (a, share(&desired, cap, a)),
                (b, share(&desired, cap, b)),
                (c, next),
            ] {
                assert_eq!(
                    budget.grant(desired.clone(), cap, actor, old_expires, 70),
                    expected
                );
            }
            assert_eq!(
                [a, b, c]
                    .into_iter()
                    .map(|actor| budget.share(actor).unwrap_or_default())
                    .sum::<u16>(),
                cap
            );
        }

        // A second transition removes a holder whose continuation outlived
        // the original grant. Another holder stays at its already held share.
        let mut budget = IngressBudget::new(vec![a, b], 120, 35);
        assert_eq!(budget.grant(vec![a, b, c], 120, b, 10, 45), Some(40));
        assert_eq!(budget.grant(vec![a, b, c], 120, a, 11, 46), Some(40));
        assert_eq!(budget.grant(vec![a, c], 120, a, 35, 70), Some(40));
        assert_eq!(budget.grant(vec![a, c], 120, c, 35, 70), None);
        assert_eq!(budget.grant(vec![a, c], 120, c, 45, 80), Some(60));
    }

    #[test]
    fn live_ingress_grants_conserve_the_committed_cap_across_small_histories() {
        // Include a new incarnation of the lowest node. Its predecessor can
        // continue using a partitioned grant until its own deadline.
        let actors = [(1, 1), (1, 2), (2, 1), (3, 1)].map(|(id, incarnation)| NodeActor {
            node_id: Uuid::from_u128(id),
            incarnation,
        });
        let changes: Vec<_> = (0..1 << actors.len())
            .flat_map(|mask| {
                let nodes: Vec<_> = actors
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, actor)| (mask & (1 << i) != 0).then_some(actor))
                    .collect();
                [2, 5, 8]
                    .into_iter()
                    .map(move |limit| (nodes.clone(), limit))
            })
            .collect();
        for (first, first_limit) in &changes {
            for (next, limit) in &changes {
                for (last, last_limit) in &changes {
                    for gap in [1, 4, 6] {
                        let mut budget = IngressBudget::new(first.clone(), *first_limit, 5);
                        let mut live: Vec<_> = first
                            .iter()
                            .map(|&actor| (actor, share(first, *first_limit, actor).unwrap(), 5))
                            .collect();
                        for (at, nodes, limit) in [
                            (1, next, *limit),
                            (1 + gap, last, *last_limit),
                            (6 + gap, last, *last_limit),
                        ] {
                            live.retain(|&(_, _, expires)| at < expires);
                            for actor in actors {
                                if let Some(amount) =
                                    budget.grant(nodes.clone(), limit, actor, at, at + 5)
                                {
                                    live.push((actor, amount, at + 5));
                                }
                                let worst_case: u16 = actors
                                    .into_iter()
                                    .map(|actor| {
                                        live.iter()
                                            .filter(|(holder, _, _)| *holder == actor)
                                            .map(|&(_, amount, _)| amount)
                                            .max()
                                            .unwrap_or_default()
                                    })
                                    .sum();
                                assert!(worst_case <= budget.limit, "{live:?}, {budget:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn project_share_division_is_deterministic_and_conserves_capacity() {
        let node = |i| NodeActor {
            node_id: Uuid::from_u128(i),
            incarnation: 1,
        };
        let mut budget = IngressBudget::new(vec![node(1), node(2), node(9)], 1024, 20);
        assert_eq!(budget.share(node(1)), Some(342));
        assert_eq!(budget.share(node(2)), Some(341));
        assert_eq!(budget.share(node(9)), Some(341));
        assert_eq!(budget.share(node(3)), None);
        budget.nodes = vec![node(9)];
        assert_eq!(budget.share(node(9)), Some(1024));
    }
}
