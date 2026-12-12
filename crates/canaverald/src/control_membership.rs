use base64::{engine::general_purpose::STANDARD, Engine};
use canaveral_domain::{
    Actor, Change, Collection, Command, ErrorCode, Mutation, Node, NodeActor, NodeState, Object,
    PublicControlCa, Record, RecordKey, Resource, StorageResult, StoreError, Subject, Transaction,
};
use canaveral_store::{
    replication::{
        ConsensusGate, LeaderBarrier, LeaderBarrierError, LogPosition, MembershipChange,
        MembershipDomainEffect, MembershipError, MembershipIntent, Peer, PeerIdentity, Revision,
        TrustCheckpointArchive,
    },
    SqliteStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ControlMembershipRequest {
    Prepare {
        expected_revision: Revision,
        change: MembershipChange,
    },
    Apply {
        expected_revision: Revision,
    },
    Withdraw {
        intent_position: LogPosition,
    },
    Archive {
        position: LogPosition,
    },
}

pub struct MembershipRefusal {
    pub code: ErrorCode,
    pub leader: Option<SocketAddr>,
    pub archive: Option<ArchiveFailure>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveFailure {
    pub position: LogPosition,
    pub reason: &'static str,
    pub missing_signers: BTreeMap<Uuid, &'static str>,
}

impl From<ArchiveFailure> for MembershipRefusal {
    fn from(archive: ArchiveFailure) -> Self {
        Self {
            code: ErrorCode::Unavailable,
            leader: None,
            archive: Some(archive),
        }
    }
}

impl From<ErrorCode> for MembershipRefusal {
    fn from(code: ErrorCode) -> Self {
        Self {
            code,
            leader: None,
            archive: None,
        }
    }
}

fn membership_error(error: MembershipError) -> MembershipRefusal {
    match error {
        MembershipError::Unavailable | MembershipError::EvidenceUnavailable => {
            ErrorCode::Unavailable
        }
        MembershipError::StaleRevision
        | MembershipError::Interrupted(_)
        | MembershipError::InProgress
        | MembershipError::IntentConflict
        | MembershipError::LearnerBehind
        | MembershipError::StaleLearner => ErrorCode::OperationConflict,
        MembershipError::CheckpointRequired(_) => ErrorCode::ControlCheckpointRequired,
        MembershipError::LeafKeyInactive => ErrorCode::ControlLeafKeyInactive,
        MembershipError::InvalidConfiguration => ErrorCode::InvalidRequest,
        MembershipError::PolicyRefused => ErrorCode::Forbidden,
    }
    .into()
}

pub async fn execute(
    store: &SqliteStore,
    id: Uuid,
    request: ControlMembershipRequest,
    collect: impl AsyncFnOnce(
        LogPosition,
    )
        -> Result<std::collections::BTreeMap<Uuid, Vec<u8>>, MembershipRefusal>,
) -> Result<Value, MembershipRefusal> {
    local_membership_authority(store.identity().node_id, store.leader_barrier().await)?;
    execute_local(store, id, request, collect).await
}

fn local_membership_authority(
    local: Uuid,
    barrier: Result<LeaderBarrier, LeaderBarrierError>,
) -> Result<(), MembershipRefusal> {
    match barrier {
        Ok(barrier) if barrier.leader.node_id != local => match barrier.api_address {
            Some(address) => Err(MembershipRefusal {
                code: ErrorCode::ControlLeaderRequired,
                leader: Some(address),
                archive: None,
            }),
            None => Err(ErrorCode::ControlLeaderAddressUnavailable.into()),
        },
        Err(LeaderBarrierError::QuorumUnavailable) => {
            Err(ErrorCode::ControlQuorumUnavailable.into())
        }
        Ok(_) => Ok(()),
    }
}

async fn execute_local(
    store: &SqliteStore,
    id: Uuid,
    request: ControlMembershipRequest,
    collect: impl AsyncFnOnce(
        LogPosition,
    )
        -> Result<std::collections::BTreeMap<Uuid, Vec<u8>>, MembershipRefusal>,
) -> Result<Value, MembershipRefusal> {
    match request {
        ControlMembershipRequest::Prepare {
            expected_revision,
            change,
        } => {
            if matches!(
                change,
                MembershipChange::UpdateEndpoints {
                    leaf_spki: Some(_),
                    ..
                }
            ) || matches!(change, MembershipChange::RetireLeafPin { .. })
            {
                return Err(ErrorCode::InvalidRequest.into());
            }
            validate_learner(store, &change).await?;
            let position = store
                .prepare_membership(MembershipIntent {
                    operation_id: id,
                    expected_revision,
                    change,
                })
                .await
                .map_err(membership_error)?;
            Ok(json!({"operationId": id, "position": position}))
        }
        ControlMembershipRequest::Apply { expected_revision } => {
            let receipt = store
                .apply_membership(id, expected_revision)
                .await
                .map_err(membership_error)?;
            Ok(
                json!({"operationId": id, "position": receipt.position, "withdrawn": receipt.aborted}),
            )
        }
        ControlMembershipRequest::Withdraw { intent_position } => {
            let receipt = store
                .abort_membership(id, intent_position)
                .await
                .map_err(membership_error)?;
            Ok(
                json!({"operationId": id, "position": receipt.position, "withdrawn": receipt.aborted}),
            )
        }
        ControlMembershipRequest::Archive { position } => {
            let signatures = collect(position).await?;
            store
                .archive_trust_checkpoint(TrustCheckpointArchive {
                    position,
                    signatures,
                })
                .await
                .map_err(membership_error)?;
            Ok(json!({"operationId": id, "position": position}))
        }
    }
}

async fn validate_learner(
    store: &SqliteStore,
    change: &MembershipChange,
) -> Result<(), MembershipRefusal> {
    let (peer, ca, pin) = match change {
        MembershipChange::AddLearner {
            peer,
            ca,
            leaf_spki,
            ..
        } => (peer, ca, leaf_spki),
        _ => return Ok(()),
    };
    let pin = pin.as_deref().ok_or(ErrorCode::InvalidRequest)?;
    let snapshot = store
        .read_control_snapshot()
        .await
        .map_err(|_| ErrorCode::ControlQuorumUnavailable)?
        .ok_or(ErrorCode::ControlQuorumUnavailable)?;
    let node = snapshot
        .nodes
        .iter()
        .find(|node| node.id == peer.identity.node_id);
    if snapshot.installation_id != peer.identity.installation_id
        || snapshot.epoch != peer.identity.epoch
        || !ControlDomainEffect.eligible_learner(node, peer, ca, Some(pin))
    {
        return Err(ErrorCode::NotFound.into());
    }
    Ok(())
}

/// Projects the loss of control authority into the node resource in the
/// membership apply transaction.
pub struct ControlDomainEffect;

impl MembershipDomainEffect for ControlDomainEffect {
    fn version(&self) -> &str {
        "canaveral-control-role/2"
    }

    fn eligible_learner(
        &self,
        node: Option<&Node>,
        peer: &Peer,
        ca: &PublicControlCa,
        leaf_spki: Option<&[u8]>,
    ) -> bool {
        node.zip(leaf_spki).is_some_and(|(node, leaf_spki)| {
            node.id == peer.identity.node_id
                && node.cluster.incarnation == peer.identity.incarnation
                && node.cluster.state == NodeState::Active
                && node.cluster.roles.control
                && node
                    .cluster
                    .control_ca
                    .as_ref()
                    .is_none_or(|recorded| recorded == ca)
                && node.cluster.identity.enrolment_public_key.as_ref()
                    == Some(&STANDARD.encode(leaf_spki))
        })
    }

    fn remove_control_authority(
        &self,
        rows: &mut dyn Transaction,
        identity: PeerIdentity,
        _: LogPosition,
    ) -> StorageResult<()> {
        let subject = Subject::Object(Object {
            collection: Collection::Nodes,
            id: identity.node_id,
        });
        let key = RecordKey::Subject(subject);
        match rows.get(&key)? {
            Some(Record::Resource(Resource::Node(mut node))) => {
                if node.cluster.incarnation != identity.incarnation
                    || (!node.cluster.roles.control && node.cluster.control_ca.is_none())
                {
                    return Ok(());
                }
                node.cluster.roles.control = false;
                node.cluster.control_ca = None;
                node.version = node.version.checked_add(1).ok_or(StoreError::Corrupt)?;
                let resource = Resource::Node(node);
                rows.put(key, Record::Resource(resource.clone()))?;
                rows.append_change(subject, Change::Upsert { resource })
            }
            None | Some(Record::Tombstone) => Ok(()),
            _ => Err(StoreError::Corrupt),
        }
    }
}

/// A control voter may relay an authenticated host's report and the
/// checkpoint confirmation or mesh identity rotation from the enrolment
/// connection. The store binds
/// the sender to a committed voter before it consults this gate.
pub struct ControlRelayGate;

impl ConsensusGate for ControlRelayGate {
    fn requires_durable_admission(&self) -> bool {
        false
    }

    fn allow_node_relay(&self, _: PeerIdentity, actor: NodeActor, command: &Command) -> bool {
        let Command::V2(command) = command;
        if command.actor != Actor::Node(actor) {
            return false;
        }
        match &command.mutation {
            Mutation::ReportInventory {
                node_id,
                incarnation,
                ..
            } => *node_id == actor.node_id && *incarnation == actor.incarnation,
            Mutation::ObserveHost { node, .. } | Mutation::ConfirmControlSet { node, .. } => {
                *node == actor
            }
            Mutation::RotateNodeIdentity { node, identity } => {
                *node == actor && command.if_match.is_some() && identity.mesh_endpoint().is_some()
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::{CommandV2, ControlSetConfirmation, HostPlatform, NodeInventory};

    fn identity(id: u128) -> PeerIdentity {
        PeerIdentity {
            installation_id: Uuid::from_u128(40),
            node_id: Uuid::from_u128(id),
            incarnation: 1,
            epoch: 1,
        }
    }

    #[test]
    fn mesh_relay_is_bound_to_the_node_and_conditional_version() {
        let sender = identity(42);
        let actor = NodeActor {
            node_id: identity(43).node_id,
            incarnation: 2,
        };
        let rotate = |target, if_match| {
            Command::V2(CommandV2 {
                actor: Actor::Node(actor),
                at: 1,
                mutation: Mutation::RotateNodeIdentity {
                    node: target,
                    identity: canaveral_domain::PublicNodeIdentity {
                        mesh_public_key: "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=".into(),
                        endpoints: vec!["wg://192.0.2.1:51820".into()],
                        ..Default::default()
                    },
                },
                operation: None,
                if_match,
            })
        };
        let eligible = |target, version| {
            ControlRelayGate.allow_node_relay(sender, actor, &rotate(target, version))
        };
        assert!(eligible(actor, Some(1)));
        assert!(!eligible(actor, None));
        assert!(!eligible(
            NodeActor {
                node_id: sender.node_id,
                ..actor
            },
            Some(1)
        ));
        assert!(!eligible(
            NodeActor {
                incarnation: 1,
                ..actor
            },
            Some(1)
        ));
    }

    #[test]
    fn membership_execution_maps_a_failed_quorum_barrier() {
        let error = local_membership_authority(
            Uuid::from_u128(42),
            Err(LeaderBarrierError::QuorumUnavailable),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::ControlQuorumUnavailable);
        assert!(error.leader.is_none());
    }

    #[test]
    fn membership_execution_requires_an_address_only_for_a_remote_leader() {
        let leader = identity(42);
        let mut barrier = LeaderBarrier {
            leader,
            through: LogPosition {
                index: 1,
                term: 1,
                leader: leader.node_id,
            },
            api_address: None,
        };
        assert!(local_membership_authority(leader.node_id, Ok(barrier)).is_ok());
        let remote = identity(43).node_id;
        let refused = local_membership_authority(remote, Ok(barrier)).unwrap_err();
        assert_eq!(refused.code, ErrorCode::ControlLeaderAddressUnavailable);
        assert!(refused.leader.is_none());
        barrier.api_address = Some(([127, 0, 0, 1], 12000).into());
        let refused = local_membership_authority(remote, Ok(barrier)).unwrap_err();
        assert_eq!(refused.code, ErrorCode::ControlLeaderRequired);
        assert_eq!(refused.leader, barrier.api_address);
    }

    #[test]
    fn node_relay_is_bound_to_the_reporting_identity_and_command() {
        let sender = identity(42);
        let actor = NodeActor {
            node_id: identity(43).node_id,
            incarnation: 2,
        };
        let inventory = NodeInventory {
            platform: HostPlatform::Linux,
            architecture: "aarch64".into(),
            logical_cpus: 1,
            memory_bytes: 4096,
            gpu_memory_bytes: None,
            disk: None,
            os_name: None,
            os_version: None,
            virtualisation: None,
            health: None,
            reported_at: 1,
        };
        let report = |incarnation| Mutation::ReportInventory {
            node_id: actor.node_id,
            incarnation,
            inventory: inventory.clone(),
        };
        let confirm = |node| Mutation::ConfirmControlSet {
            node,
            confirmation: ControlSetConfirmation {
                epoch: 1,
                term: 1,
                index: 1,
                leader: sender.node_id,
                voter_sets: vec![[sender.node_id].into_iter().collect()],
            },
        };
        let allowed = |body_actor, mutation| {
            ControlRelayGate.allow_node_relay(
                sender,
                actor,
                &Command::V2(CommandV2 {
                    actor: body_actor,
                    mutation,
                    at: 1,
                    operation: None,
                    if_match: None,
                }),
            )
        };
        assert!(allowed(Actor::Node(actor), report(actor.incarnation)));
        assert!(allowed(Actor::Node(actor), confirm(actor)));
        assert!(!allowed(Actor::Node(actor), report(1)));
        assert!(!allowed(
            Actor::Node(actor),
            confirm(NodeActor {
                node_id: sender.node_id,
                ..actor
            })
        ));
        assert!(!allowed(Actor::Internal, report(actor.incarnation)));
        assert!(!allowed(
            Actor::Node(actor),
            Mutation::RemoveNode {
                node: actor,
                force: false
            }
        ));
    }
}
