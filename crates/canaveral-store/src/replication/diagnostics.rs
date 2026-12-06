use super::{Configuration, LogPosition, PeerProgress, PromotionBlocker, Replication};
use crate::raft::{LogId, Node};
use openraft::async_runtime::WatchReceiver;
use std::collections::BTreeMap;
use uuid::Uuid;

// Metrics are for operator diagnostics. Admission and promotion perform
// their own live Raft and authenticated applied-position checks.
pub(super) fn applied_position(node: &Node) -> Option<LogId> {
    let metrics = node.metrics();
    let state = metrics.borrow_watched();
    state.last_applied
}

impl Replication {
    pub(crate) fn peer_progress(
        &self,
        configuration: &Configuration,
        changing: bool,
    ) -> BTreeMap<Uuid, PeerProgress> {
        let Ok(node) = self.node() else {
            return BTreeMap::new();
        };
        let metrics = node.metrics();
        let metrics = metrics.borrow_watched();
        let seen = self.contacts.lock().unwrap();
        let now = self.clock().now();
        configuration
            .peers
            .iter()
            .map(|(id, peer)| {
                let contact = seen
                    .get(id)
                    .filter(|contact| contact.identity == peer.identity);
                let local = *id == self.local.node_id;
                let matched = if local {
                    None
                } else {
                    metrics
                        .replication
                        .as_ref()
                        .and_then(|replication| replication.get(id))
                        .and_then(|matched| matched.as_ref())
                        .map(LogPosition::from_log_id)
                };
                let applied = if local {
                    metrics.last_applied.as_ref().map(LogPosition::from_log_id)
                } else {
                    contact.and_then(|contact| contact.applied)
                };
                let promotion_blocker = configuration.learners.get(id).and_then(|_| {
                    if changing || configuration.voter_sets.len() != 1 {
                        Some(PromotionBlocker::ConfigurationChanging)
                    } else if let (Some(applied), Some(tail), Some(revision)) =
                        (applied, metrics.last_log_index, configuration.revision)
                    {
                        if *id != self.local.node_id
                            && metrics.current_leader != Some(self.local.node_id)
                        {
                            Some(PromotionBlocker::UnknownProgress)
                        } else if applied.index < revision.index {
                            Some(PromotionBlocker::EnrollmentNotApplied)
                        } else if applied.index.saturating_add(64) < tail {
                            Some(PromotionBlocker::BehindLeader)
                        } else {
                            None
                        }
                    } else {
                        Some(PromotionBlocker::UnknownProgress)
                    }
                });
                (
                    *id,
                    PeerProgress {
                        matched,
                        applied,
                        last_contact_age: contact
                            .map(|contact| now.saturating_duration_since(contact.at)),
                        promotion_blocker,
                    },
                )
            })
            .collect()
    }
}
