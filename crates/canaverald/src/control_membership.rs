use base64::{engine::general_purpose::STANDARD, Engine};
use canaveral_domain::{
    Change, Collection, ErrorCode, Object, Record, RecordKey, Resource, StorageResult, StoreError,
    Subject, Transaction,
};
use canaveral_store::{
    replication::{
        LeaderBarrier, LeaderBarrierError, LogPosition, MembershipChange, MembershipDomainEffect,
        MembershipError, MembershipIntent, PeerIdentity, Revision, TrustCheckpointArchive,
    },
    SqliteStore,
};
use serde::Deserialize;
use serde_json::{json, Value};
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
}

impl From<ErrorCode> for MembershipRefusal {
    fn from(code: ErrorCode) -> Self {
        Self { code, leader: None }
    }
}

fn membership_error(error: MembershipError) -> MembershipRefusal {
    match error {
        MembershipError::Unavailable | MembershipError::EvidenceUnavailable => {
            ErrorCode::Unavailable
        }
        MembershipError::StaleRevision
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
        Ok(barrier) if barrier.leader.node_id != local => Err(MembershipRefusal {
            code: ErrorCode::ControlLeaderRequired,
            leader: barrier.api_address,
        }),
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
            if let Some(pending) = store
                .view()
                .await
                .map_err(membership_error)?
                .pending
                .filter(|pending| pending.intent.operation_id == id)
            {
                validate_learner(store, &pending.intent.change).await?;
            }
            let receipt = store
                .apply_membership(id, expected_revision)
                .await
                .map_err(membership_error)?;
            Ok(
                json!({"operationId": id, "position": receipt.position, "withdrawn": receipt.withdrawn}),
            )
        }
        ControlMembershipRequest::Withdraw { intent_position } => {
            let receipt = store
                .withdraw_membership(id, intent_position)
                .await
                .map_err(membership_error)?;
            Ok(
                json!({"operationId": id, "position": receipt.position, "withdrawn": receipt.withdrawn}),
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
    let (identity, pin) = match change {
        MembershipChange::AddLearner {
            peer, leaf_spki, ..
        } => (peer.identity, leaf_spki),
        _ => return Ok(()),
    };
    let pin = pin
        .as_ref()
        .map(|pin| STANDARD.encode(pin))
        .ok_or(ErrorCode::InvalidRequest)?;
    let snapshot = store
        .read_control_snapshot()
        .await
        .map_err(|_| ErrorCode::ControlQuorumUnavailable)?
        .ok_or(ErrorCode::ControlQuorumUnavailable)?;
    if snapshot.installation_id != identity.installation_id
        || snapshot.epoch != identity.epoch
        || !snapshot.nodes.iter().any(|node| {
            node.id == identity.node_id
                && node.cluster.incarnation == identity.incarnation
                && node.cluster.state == canaveral_domain::NodeState::Active
                && node.cluster.roles.control
                && node.cluster.identity.enrolment_public_key.as_ref() == Some(&pin)
        })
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
        "canaveral-control-role/1"
    }

    fn eligible_learner(
        &self,
        node: Option<&canaveral_domain::Node>,
        peer: &canaveral_store::replication::Peer,
        _: &canaveral_domain::PublicControlCa,
        leaf_spki: Option<&[u8]>,
    ) -> bool {
        node.zip(leaf_spki).is_some_and(|(node, leaf_spki)| {
            node.id == peer.identity.node_id
                && node.cluster.incarnation == peer.identity.incarnation
                && node.cluster.state == canaveral_domain::NodeState::Active
                && node.cluster.roles.control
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
