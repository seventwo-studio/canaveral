//! Vouching: how a member whose own configuration is behind learns which
//! Raft voters to admit, without taking a sender's word for its own role.
//!
//! A member admits Raft traffic (votes and a leader's appends and snapshots)
//! only from voters of its own committed or effective configuration. A
//! member that missed configuration entries does not list the voters the
//! cluster has added since, so it would refuse exactly the leader that could
//! bring it up to date. It therefore asks the voters it does list for theirs.
//! A voter it trusts is already trusted to lead it and to send it any log
//! entry, so believing that voter's list widens nothing a trusted voter could
//! not already do. A learner's own claim is never believed: the answer counts
//! only from a responder this member admits as a Raft voter.
//!
//! A responder reports only its committed configuration, never its
//! effective one. A configuration entry that has not committed can still be
//! abandoned: a later leader truncates it and the responder falls back to an
//! earlier configuration, while the asker, which never stored that entry,
//! keeps the same basis. Had the asker learned the abandoned proposal's
//! voters, nothing would ever take them back, because the corrected answer
//! carries an earlier revision and counts as older. A committed configuration
//! is never truncated, and the committed configurations of any two members
//! lie on the same chain, so a later revision is always the newer answer.
//! A voter that only an uncommitted proposal adds therefore gains no
//! authority over a member that has not stored that proposal itself; Raft
//! still lets a voter that did store it lead and commit it.
//!
//! What a member learns this way admits Raft traffic and channels only. It
//! never gives client authority, which stays with the member's own committed
//! and effective configurations. It lasts only while the member's effective
//! configuration stays the one it was learned under: any new configuration
//! entry, which the vouched leader sends first, replaces it.

use super::{
    consensus_voter, deadline, memberships, valid_peer, Peer, PeerIdentity, Replication, Request,
    Response, HEARTBEAT, MAX_PEERS,
};
use crate::raft::LogId;
use std::{collections::BTreeMap, sync::atomic::Ordering, sync::Arc, time::Duration};
use uuid::Uuid;

/// The bound on one round of asking.
const VOUCH_TIMEOUT: Duration = Duration::from_secs(1);
/// The pause between rounds while this member keeps refusing peers.
const VOUCH_INTERVAL: Duration = Duration::from_millis(250);

/// Raft voters that voters this member trusts reported.
#[derive(Default)]
pub(super) struct Vouched {
    /// This member's effective configuration when they were learned.
    basis: Option<LogId>,
    /// The latest committed configuration among the responders.
    source: Option<LogId>,
    voters: BTreeMap<Uuid, Peer>,
}

impl Vouched {
    /// Whether `peer`, with its incarnation, was vouched for while this
    /// member's effective configuration is `basis`.
    pub(super) fn admits(&self, basis: Option<LogId>, peer: PeerIdentity) -> bool {
        basis.is_some()
            && self.basis == basis
            && self
                .voters
                .get(&peer.node_id)
                .is_some_and(|vouched| vouched.identity == peer)
    }

    pub(super) fn peer(&self, basis: Option<LogId>, id: Uuid) -> Option<Peer> {
        (basis.is_some() && self.basis == basis)
            .then(|| self.voters.get(&id).cloned())
            .flatten()
    }

    fn peers(&self, basis: Option<LogId>) -> Vec<Peer> {
        if self.basis == basis {
            self.voters.values().cloned().collect()
        } else {
            Vec::new()
        }
    }

    /// Keeps the list from the responder with the latest committed
    /// configuration, and the union of lists from responders at that same
    /// one, which are the same configuration.
    pub(super) fn merge(
        &mut self,
        local: PeerIdentity,
        basis: Option<LogId>,
        source: Option<LogId>,
        voters: Vec<Peer>,
    ) {
        if self.basis != basis {
            *self = Self {
                basis,
                ..Self::default()
            };
        }
        if source.is_none()
            || voters.len() > MAX_PEERS
            || voters
                .iter()
                .any(|peer| peer.identity.node_id != local.node_id && !valid_peer(local, peer))
        {
            return;
        }
        let voters = voters
            .into_iter()
            .filter(|peer| peer.identity.node_id != local.node_id);
        match source.cmp(&self.source) {
            std::cmp::Ordering::Greater => {
                self.source = source;
                self.voters = voters.map(|peer| (peer.identity.node_id, peer)).collect();
            }
            std::cmp::Ordering::Equal => {
                for peer in voters {
                    if self.voters.len() < MAX_PEERS {
                        self.voters.entry(peer.identity.node_id).or_insert(peer);
                    }
                }
            }
            std::cmp::Ordering::Less => {}
        }
    }
}

impl Replication {
    /// Asks this member's trusted voters for theirs after it refused a peer
    /// of its group. A worker of the lane, so it stops with the store.
    pub(super) async fn vouch(self: Arc<Self>) {
        loop {
            self.clock().sleep(HEARTBEAT).await;
            #[cfg(test)]
            if self.options.vouch_disabled.load(Ordering::Acquire) {
                continue;
            }
            if self.refused_peer.swap(false, Ordering::AcqRel) {
                let _ = deadline(self.clock(), VOUCH_TIMEOUT, async {
                    self.vouch_once().await;
                    Ok(())
                })
                .await;
                self.clock().sleep(VOUCH_INTERVAL).await;
            }
        }
    }

    pub(super) async fn vouch_once(self: &Arc<Self>) {
        let local = self.local;
        let Ok(node) = self.node() else {
            return;
        };
        let Ok((basis, mut peers)) = node
            .with_raft_state(move |state| {
                let (committed, effective) = memberships(state);
                let mut peers = BTreeMap::new();
                for membership in [effective, committed] {
                    for id in membership.voter_ids() {
                        if let Some(member) = membership.get_node(&id) {
                            let peer = member.peer(local);
                            if id != local.node_id && consensus_voter(peer.identity, state) {
                                peers.entry(id).or_insert(peer);
                            }
                        }
                    }
                }
                (*effective.log_id(), peers)
            })
            .await
        else {
            return;
        };
        if basis.is_none() {
            return;
        }
        for peer in self.vouched.lock().unwrap().peers(basis) {
            peers.entry(peer.identity.node_id).or_insert(peer);
        }
        let asks = peers.into_values().map(|peer| async move {
            // `rpc` admits the answer only from a responder this member
            // trusts as a Raft voter, its own or already vouched for.
            self.rpc(&peer, Request::Voters, VOUCH_TIMEOUT).await.ok()
        });
        let answers = futures_util::future::join_all(asks).await;
        let mut vouched = self.vouched.lock().unwrap();
        for answer in answers.into_iter().flatten() {
            if let Response::Voters {
                basis: source,
                voters,
            } = answer
            {
                vouched.merge(local, basis, source, voters);
            }
        }
    }
}
