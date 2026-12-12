//! The Raft admission and applied-trust boundaries for ordinary renewal.
use crate::{
    control_features::OrdinaryRenewal,
    control_membership::ControlRelayGate,
    control_proof::{ca_public_key, Checkpoint},
};
use canaveral_domain::{
    check_lease_renewal, Actor, Command, LeaseRenewal, Mutation, NodeActor, Reader,
    LEASE_DURATION_NS, LEASE_EPOCH,
};
use canaveral_store::replication::{
    ConsensusGate, DurableChange, GateDecision, GateEntry, GateRequest, GateState, PeerIdentity,
    RenewalInstant,
};
use canaveral_supervisor::{
    renewal::{ConfigurationInput, Heartbeat, LeaseDuration, LogId, Roster, VerifiedEnvelope},
    BootClock, Outcome, RenewalAccess,
};
use std::io;
use tokio::sync::{mpsc, oneshot};

pub struct ControlRenewalGate {
    feature: OrdinaryRenewal,
    clock: Option<BootClock>,
}

impl ControlRenewalGate {
    pub fn new(feature: OrdinaryRenewal) -> Self {
        Self {
            feature,
            clock: BootClock::open(),
        }
    }

    fn admit_entries(&self, entries: &[GateEntry<'_>], local_term: Option<u64>) -> GateDecision {
        for entry in entries {
            let proposing = entry.index.is_none();
            if proposing && self.feature.enabled() && entry.voter_sets.is_some() {
                return GateDecision::Refuse;
            }
            if proposing && !self.feature.enabled() && entry.command.is_some_and(admission_command)
            {
                return GateDecision::Refuse;
            }
            if let Some((actor, renewal, committing_term)) = entry.command.and_then(renewal_command)
            {
                if (proposing && !self.feature.enabled())
                    || actor != Actor::Internal
                    || entry.leader_command.is_none()
                    || renewal.execution.epoch != LEASE_EPOCH
                    || (proposing && local_term.is_some_and(|term| term != committing_term))
                    || entry
                        .position
                        .is_some_and(|position| position.term != committing_term)
                {
                    return GateDecision::Refuse;
                }
            }
        }
        GateDecision::Allow
    }
}

impl ConsensusGate for ControlRenewalGate {
    fn check(&self, request: GateRequest<'_>) -> GateDecision {
        let (peer, entries, term) = match request {
            GateRequest::Campaign { local, .. } => (local, &[][..], None),
            GateRequest::Vote { candidate, .. } => (candidate, &[][..], None),
            GateRequest::Append {
                leader,
                entries,
                term,
                ..
            } => (leader, entries, Some(term)),
        };
        if peer.epoch != LEASE_EPOCH {
            return GateDecision::Refuse;
        }
        self.admit_entries(entries, term)
    }

    fn authorize(
        &self,
        change: &DurableChange<'_>,
        _: &mut GateState<'_>,
    ) -> io::Result<GateDecision> {
        Ok(match change {
            DurableChange::Append { local, entries, .. } if local.epoch == LEASE_EPOCH => {
                self.admit_entries(entries, None)
            }
            DurableChange::Vote { local, .. } if local.epoch != LEASE_EPOCH => GateDecision::Refuse,
            DurableChange::Append { .. } => GateDecision::Refuse,
            _ => GateDecision::Allow,
        })
    }

    fn allow_node_relay(&self, sender: PeerIdentity, actor: NodeActor, command: &Command) -> bool {
        ControlRelayGate.allow_node_relay(sender, actor, command)
    }

    fn is_renewal(&self, command: &Command) -> bool {
        renewal_command(command).is_some()
    }

    fn requires_single_voter(&self, Command::V2(body): &Command) -> bool {
        matches!(
            body.mutation,
            Mutation::AdvanceClock { .. } | Mutation::RemotePlacement { .. }
        )
    }

    fn renewal_execution_key(&self, command: &Command) -> Option<uuid::Uuid> {
        renewal_command(command).map(|(_, renewal, _)| renewal.execution.execution_generation)
    }

    fn retired_renewal_execution_key(&self, Command::V2(body): &Command) -> Option<uuid::Uuid> {
        match body.mutation {
            Mutation::RetireProtectedExecution {
                execution_generation,
            } => Some(execution_generation),
            _ => None,
        }
    }

    fn requires_leader_proof(&self, command: &Command) -> bool {
        let Command::V2(body) = command;
        admission_command(command)
            || matches!(
                body.mutation,
                Mutation::RemotePlacement { .. }
                    | Mutation::CheckHostnameWrappingKey { .. }
                    | Mutation::UpdateHostnameAcmeAccount { .. }
                    | Mutation::BeginHostnameOrder { .. }
                    | Mutation::RefreshHostnameProof { .. }
            )
            || matches!(
                &body.mutation,
                Mutation::UpdateHostnameOrder { update, .. } if update.requires_local_order_leader()
            )
    }

    fn renewal_clock(&self) -> Option<RenewalInstant> {
        let (origin, elapsed) = self.clock.as_ref()?.sample_non_decreasing()?;
        Some(RenewalInstant {
            origin,
            elapsed_nanos: elapsed.0,
        })
    }

    fn validate_renewal_signing(&self, command: &Command, reader: &dyn Reader) -> bool {
        self.feature.enabled()
            && matches!(renewal_command(command), Some((Actor::Internal, renewal, _))
                if matches!(check_lease_renewal(reader, renewal), Ok(Ok(()))))
    }
}

fn admission_command(Command::V2(body): &Command) -> bool {
    matches!(body.mutation, Mutation::AdmitProtectedExecution { .. })
}

fn renewal_command(Command::V2(body): &Command) -> Option<(Actor, &LeaseRenewal, u64)> {
    match &body.mutation {
        Mutation::RenewProtectedExecution {
            renewal,
            committing_term,
        } => Some((body.actor, renewal, *committing_term)),
        _ => None,
    }
}

/// Use only with a locally applied checkpoint or the member's locally verified
/// checkpoint chain. A checkpoint supplied by an individual reply is untrusted.
pub fn roster_from_verified_checkpoint(checkpoint: &Checkpoint) -> Option<Roster> {
    let [voters] = checkpoint.voter_sets.as_slice() else {
        return None;
    };
    if checkpoint.epoch != LEASE_EPOCH || voters.is_empty() {
        return None;
    }
    let position = checkpoint.position;
    let keys = voters
        .iter()
        .map(|&id| {
            let key = ca_public_key(checkpoint.authorities.get(&id)?).ok()?;
            (key.len() == 65 && key.first() == Some(&4)).then_some((id, key))
        })
        .collect::<Option<_>>()?;
    Some(Roster {
        installation: checkpoint.installation_id,
        epoch: checkpoint.epoch,
        id: LogId {
            index: position.index,
            term: position.term,
            leader: position.leader,
        },
        keys,
    })
}

/// Projection from the provisioned, independently verified control chain.
/// The supervisor checks this against its durable first-placement pin.
pub struct HostRenewalTrust {
    roster: Roster,
}

impl HostRenewalTrust {
    pub fn from_verified_checkpoint(checkpoint: &Checkpoint) -> Option<Self> {
        Some(Self {
            roster: roster_from_verified_checkpoint(checkpoint)?,
        })
    }

    pub fn configuration(&self) -> ConfigurationInput<'_> {
        let duration = LeaseDuration(LEASE_DURATION_NS);
        ConfigurationInput {
            roster: &self.roster,
            duration,
            authenticated_digest: self.roster.configuration_digest(duration),
        }
    }
}

/// Requests the daemon can submit to an already admitted supervisor.
pub enum SupervisorHeartbeat {
    Record {
        retry: Option<u64>,
        reply: oneshot::Sender<Result<Heartbeat, Outcome>>,
    },
    Deliver(Box<VerifiedEnvelope>),
}

impl SupervisorHeartbeat {
    /// Run on the supervisor's owning thread with its short renewal-only loan.
    pub fn dispatch(self, client: &mut impl RenewalAccess) {
        match self {
            Self::Record { retry, reply } => {
                let _ = reply.send(client.record_request(retry));
            }
            Self::Deliver(envelope) => client.deliver(&envelope),
        }
    }
}

/// The transport's side of a bounded supervisor mailbox. The placement
/// package owns the receiver and attaches the sender to its execution task.
pub struct HostHeartbeats(mpsc::Sender<SupervisorHeartbeat>);

impl HostHeartbeats {
    pub fn channel() -> (Self, mpsc::Receiver<SupervisorHeartbeat>) {
        let (sender, receiver) = mpsc::channel(1);
        (Self(sender), receiver)
    }

    pub async fn record_request(&self, retry: Option<u64>) -> Option<Result<Heartbeat, Outcome>> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(SupervisorHeartbeat::Record { retry, reply })
            .await
            .ok()?;
        result.await.ok()
    }

    pub async fn deliver(&self, reply: VerifiedEnvelope) {
        let _ = self
            .0
            .send(SupervisorHeartbeat::Deliver(Box::new(reply)))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use uuid::Uuid;

    #[test]
    fn fixed_epoch_rejects_both_voter_changes_and_learner_only_entries() {
        let id = Uuid::from_u128(31);
        let other = Uuid::from_u128(32);
        let gate = ControlRenewalGate::new(OrdinaryRenewal::FixedEpoch);
        let ordinary = ControlRenewalGate::new(OrdinaryRenewal::Disabled);
        let peer = PeerIdentity {
            installation_id: Uuid::from_u128(30),
            node_id: id,
            incarnation: 1,
            epoch: LEASE_EPOCH,
        };
        for sets in [
            vec![BTreeSet::from([id])],
            vec![BTreeSet::from([id]), BTreeSet::from([id, other])],
        ] {
            let entries = [GateEntry {
                index: None,
                position: None,
                command: None,
                voter_sets: Some(&sets),
                leader_command: None,
            }];
            let request = || GateRequest::Append {
                leader: peer,
                term: 1,
                committed_index: None,
                entries: &entries,
            };
            assert_eq!(ordinary.check(request()), GateDecision::Allow);
            assert_eq!(gate.check(request()), GateDecision::Refuse);
        }
        assert_eq!(
            gate.check(GateRequest::Campaign {
                local: peer,
                current_term: 1
            }),
            GateDecision::Allow
        );
        assert_eq!(
            gate.check(GateRequest::Campaign {
                local: PeerIdentity { epoch: 2, ..peer },
                current_term: 1
            }),
            GateDecision::Refuse
        );
    }

    #[test]
    fn proposal_switch_does_not_change_follower_admission() {
        use canaveral_store::replication::{LeaderCommandPhase, LogPosition};
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../canaveral-domain/tests/command_v2.json"))
                .unwrap();
        let commands = fixture["commands"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(|wire| serde_json::from_value::<Command>(wire).unwrap())
            .filter(|command| admission_command(command) || renewal_command(command).is_some());
        let off = ControlRenewalGate::new(OrdinaryRenewal::Disabled);
        let on = ControlRenewalGate::new(OrdinaryRenewal::FixedEpoch);
        let id = Uuid::from_u128(1);
        let peer = PeerIdentity {
            installation_id: id,
            node_id: id,
            incarnation: 1,
            epoch: 1,
        };
        for command in commands {
            let check = |gate: &ControlRenewalGate, index: Option<u64>, term| {
                gate.check(GateRequest::Append {
                    leader: peer,
                    term,
                    committed_index: Some(2),
                    entries: &[GateEntry {
                        index,
                        position: index.map(|index| LogPosition {
                            index,
                            term,
                            leader: id,
                        }),
                        command: Some(&command),
                        voter_sets: None,
                        leader_command: Some(LeaderCommandPhase::Intent),
                    }],
                })
            };
            assert_eq!(check(&off, None, 1), GateDecision::Refuse);
            assert_eq!(check(&on, None, 1), GateDecision::Allow);
            assert_eq!(check(&off, Some(3), 1), GateDecision::Allow);
            assert_eq!(check(&on, Some(3), 1), GateDecision::Allow);
            if renewal_command(&command).is_some() {
                assert_eq!(check(&off, Some(3), 2), GateDecision::Refuse);
                assert_eq!(check(&on, None, 2), GateDecision::Refuse);
            }
        }
    }

    #[tokio::test]
    async fn heartbeat_mailbox_passes_only_the_original_challenge_to_the_supervisor() {
        struct LocalSupervisor(Vec<Option<u64>>);
        impl RenewalAccess for LocalSupervisor {
            fn record_request(&mut self, challenge: Option<u64>) -> Result<Heartbeat, Outcome> {
                self.0.push(challenge);
                Err(Outcome::NoOutstandingRequest)
            }
            fn deliver(&mut self, _: &VerifiedEnvelope) {
                panic!("unexpected grant");
            }
        }
        let (transport, mut requests) = HostHeartbeats::channel();
        let run = async {
            assert!(matches!(
                transport.record_request(Some(71)).await,
                Some(Err(Outcome::NoOutstandingRequest))
            ));
            assert!(matches!(
                transport.record_request(None).await,
                Some(Err(Outcome::NoOutstandingRequest))
            ));
        };
        let supervisor = async {
            let mut supervisor = LocalSupervisor(vec![]);
            for _ in 0..2 {
                requests.recv().await.unwrap().dispatch(&mut supervisor);
            }
            supervisor.0
        };
        let ((), recorded) = tokio::join!(run, supervisor);
        assert_eq!(recorded, vec![Some(71), None]);
    }
}
