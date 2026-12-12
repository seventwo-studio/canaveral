//! Committed admission for an already placed, lease-protected execution.
use crate::{
    permanent_assignment, Collection, Command, ErrorCode, Fingerprint, HostRole, Mutation,
    NodeActor, NodeState, Object, PermanentKind, PermanentProtection, PermanentState,
    PermanentWork, Reader, Record, RecordKey, RemotePlacement, RemoteResult, Resource,
    StorageResult, StoreError, Subject, Version,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const LEASE_EPOCH: u64 = 1;
pub const LEASE_DURATION_NS: u64 = 90_000_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeasePosition {
    pub term: u64,
    pub index: u64,
    pub leader: Uuid,
}

impl LeasePosition {
    fn is_valid(self) -> bool {
        self.term != 0 && self.index != 0 && !self.leader.is_nil()
    }

    fn is_genesis(self) -> bool {
        self.term == 0 && self.index == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProtectedExecution {
    pub installation_id: Uuid,
    pub workload_id: Uuid,
    pub node: NodeActor,
    pub generation: Version,
    pub execution_generation: Uuid,
    pub epoch: u64,
    pub boot_origin: Uuid,
    pub supervisor_origin: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseAdmission {
    pub execution: ProtectedExecution,
    pub binding: LeaseBinding,
    pub permit_id: Version,
    pub admission: LeasePosition,
    pub required_revocation: u64,
    pub roster: LeasePosition,
    pub voter_keys_digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LeaseBinding {
    Vm,
    /// `launch` is [`crate::container_launch_digest`] of the committed spec
    /// and pinned images at the permit's generation.
    Container {
        work: PermanentWork,
        launch: Fingerprint,
    },
}

/// All fields of the canonical v1 request, with the applied authority
/// positions the controller must carry through commit and signing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseRenewal {
    pub execution: ProtectedExecution,
    pub challenge: u64,
    pub sent_nanos: u64,
    pub roster: LeasePosition,
    pub voter_keys_digest: [u8; 32],
    pub duration_nanos: u64,
    pub term_floor: u64,
    pub permit_id: Version,
    pub admission: LeasePosition,
    pub required_revocation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseLedger {
    pub(crate) admission: LeaseAdmission,
    pub(crate) retired: bool,
    pub(crate) last: Option<AcceptedRenewal>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AcceptedRenewal {
    challenge: u64,
    digest: Fingerprint,
    sent_nanos: u64,
    term: u64,
}

impl LeaseLedger {
    pub(crate) fn record(
        mut self,
        request: &LeaseRenewal,
        term: u64,
    ) -> StorageResult<Result<Self, ErrorCode>> {
        if term == 0 || term < request.term_floor || term < request.admission.term {
            return Ok(Err(ErrorCode::InvalidRequest));
        }
        let contents = serde_json::to_vec(request).map_err(|_| StoreError::Corrupt)?;
        let digest = Fingerprint::of(&contents);
        if let Some(last) = self.last {
            if request.challenge == last.challenge && digest == last.digest && term == last.term {
                return Ok(Err(ErrorCode::AlreadyExists));
            }
            if term < last.term
                || request.challenge < last.challenge
                || (request.challenge == last.challenge && digest != last.digest)
                || (request.challenge > last.challenge && request.sent_nanos <= last.sent_nanos)
            {
                return Ok(Err(ErrorCode::OperationConflict));
            }
        }
        self.last = Some(AcceptedRenewal {
            challenge: request.challenge,
            digest,
            sent_nanos: request.sent_nanos,
            term,
        });
        Ok(Ok(self))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseRefusal {
    UnsupportedEpoch,
    NotAdmitted,
    ExecutionMismatch,
    RosterMismatch,
    InvalidRequest,
    SharedContainerHost,
}

pub fn lease_admission(
    reader: &dyn Reader,
    execution_generation: Uuid,
) -> StorageResult<Option<LeaseAdmission>> {
    Ok(lease_ledger(reader, execution_generation)?
        .filter(|record| !record.retired)
        .map(|record| record.admission))
}

pub(crate) fn lease_ledger(
    reader: &dyn Reader,
    execution_generation: Uuid,
) -> StorageResult<Option<LeaseLedger>> {
    match reader.get(&RecordKey::LeaseAdmission(execution_generation))? {
        Some(Record::LeaseLedger(ledger)) => Ok(Some(*ledger)),
        None => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

/// Find a terminal remote report's exact protected execution. The caller
/// must apply the authenticated, ordered report before using this mapping.
pub fn terminal_remote_work(Command::V2(command): &Command) -> Option<PermanentWork> {
    let Mutation::RemotePlacement { action, .. } = &command.mutation else {
        return None;
    };
    match &**action {
        RemotePlacement::Report { progress, .. }
            if matches!(
                progress.result,
                RemoteResult::Exited { .. } | RemoteResult::Refused { .. } | RemoteResult::Absent
            ) =>
        {
            Some(progress.work)
        }
        _ => None,
    }
}

pub(crate) fn container_admission(
    reader: &dyn Reader,
    work: PermanentWork,
) -> StorageResult<Option<LeaseLedger>> {
    match reader.get(&RecordKey::LeasePermit(work.permit.id))? {
        Some(Record::LeaseExecution(id)) => Ok(lease_ledger(reader, id)?
            .filter(|ledger| {
                matches!(ledger.admission.binding, LeaseBinding::Container { work: bound, .. } if bound == work)
            })),
        None => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

/// The local signing confirmation can be dropped only after the domain
/// retired this precise admission in the same apply transaction.
pub fn retired_container_execution(
    reader: &dyn Reader,
    work: PermanentWork,
) -> StorageResult<Option<Uuid>> {
    Ok(container_admission(reader, work)?
        .filter(|ledger| ledger.retired)
        .map(|ledger| ledger.admission.execution.execution_generation))
}

pub(crate) fn container_fence_floor(
    reader: &dyn Reader,
    node: NodeActor,
    executions: &[Uuid],
) -> StorageResult<Vec<Uuid>> {
    let node_floor = match reader.get(&RecordKey::PermanentFence(node))? {
        Some(Record::ExecutionRevision(revision)) => revision,
        None => 0,
        _ => return Err(StoreError::Corrupt),
    };
    let drain_floor = match reader.get(&RecordKey::PermanentDrain(node))? {
        Some(Record::ExecutionRevision(revision)) => revision,
        None => 0,
        _ => return Err(StoreError::Corrupt),
    };
    let mut fenced = Vec::new();
    for &id in executions {
        let Some(ledger) = lease_ledger(reader, id)? else {
            continue;
        };
        let LeaseBinding::Container { work, .. } = ledger.admission.binding else {
            continue;
        };
        if work.node() != node {
            continue;
        }
        let replaced = match reader.get(&RecordKey::Subject(Subject::Object(work.object)))? {
            Some(Record::Resource(Resource::Permanent(value))) => {
                value.state == PermanentState::Deleting
                    || value.generation != work.generation()
                    || work.replica >= value.spec.replica_count()
            }
            Some(Record::Pruned) | None => true,
            _ => return Err(StoreError::Corrupt),
        };
        if ledger.retired
            || replaced
            || drain_floor >= work.permit.id
            || node_floor >= work.permit.id
            || reader
                .get(&RecordKey::PermanentExecutionFence(work.permit.id))?
                .is_some()
        {
            fenced.push(id);
        }
    }
    fenced.sort_unstable();
    fenced.dedup();
    Ok(fenced)
}

pub(crate) fn check_admission(
    reader: &dyn Reader,
    admission: &LeaseAdmission,
) -> StorageResult<Result<(), LeaseRefusal>> {
    let execution = admission.execution;
    if execution.epoch != LEASE_EPOCH {
        return Ok(Err(LeaseRefusal::UnsupportedEpoch));
    }
    if admission.permit_id == 0
        || !admission.admission.is_valid()
        || !(admission.roster.is_valid() || admission.roster.is_genesis())
        || admission.roster.index > admission.admission.index
        || admission.required_revocation > admission.admission.index
        || admission.voter_keys_digest == [0; 32]
        || execution.workload_id.is_nil()
        || execution.generation == 0
        || execution.execution_generation.is_nil()
        || execution.boot_origin.is_nil()
        || execution.supervisor_origin == 0
    {
        return Ok(Err(LeaseRefusal::InvalidRequest));
    }
    if !matches!(
        reader.get(&RecordKey::Subject(Subject::Installation))?,
        Some(Record::Resource(Resource::Installation(installation)))
            if installation.id == execution.installation_id
    ) {
        return Ok(Err(LeaseRefusal::NotAdmitted));
    }
    let node = match reader.get(&RecordKey::Subject(Subject::Object(Object {
        collection: Collection::Nodes,
        id: execution.node.node_id,
    })))? {
        Some(Record::Resource(Resource::Node(node)))
            if node.cluster.state == NodeState::Active
                && node.cluster.incarnation == execution.node.incarnation =>
        {
            node
        }
        _ => return Ok(Err(LeaseRefusal::NotAdmitted)),
    };
    match admission.binding {
        LeaseBinding::Vm if node.cluster.roles.host.contains(&HostRole::Vm) => Ok(Ok(())),
        LeaseBinding::Vm => Ok(Err(LeaseRefusal::NotAdmitted)),
        LeaseBinding::Container { work, launch } => {
            let Collection::Permanent {
                project,
                resource_kind: PermanentKind::Service,
            } = work.object.collection
            else {
                return Ok(Err(LeaseRefusal::ExecutionMismatch));
            };
            if permanent_assignment(work.object, work.replica) != execution.workload_id
                || work.node() != execution.node
                || work.generation() != execution.generation
                || work.permit.id != admission.permit_id
                || work.permit.protection != PermanentProtection::Local
                || work.permit.reservation_revision.is_none()
            {
                return Ok(Err(LeaseRefusal::ExecutionMismatch));
            }
            if node.cluster.tenancy == crate::NodeTenancy::Shared {
                return Ok(Err(LeaseRefusal::SharedContainerHost));
            }
            if crate::apply::committed_container_work(&reader, &node, project, work, launch)? {
                Ok(Ok(()))
            } else {
                Ok(Err(LeaseRefusal::NotAdmitted))
            }
        }
    }
}

/// Validate solely against rows from one applied transaction or snapshot.
/// The caller checks the authenticated peer, applied position and Raft term.
pub fn check_lease_renewal(
    reader: &dyn Reader,
    renewal: &LeaseRenewal,
) -> StorageResult<Result<(), LeaseRefusal>> {
    if renewal.execution.epoch != LEASE_EPOCH {
        return Ok(Err(LeaseRefusal::UnsupportedEpoch));
    }
    if renewal.challenge == 0 || renewal.duration_nanos != LEASE_DURATION_NS {
        return Ok(Err(LeaseRefusal::InvalidRequest));
    }
    let Some(admission) = lease_admission(reader, renewal.execution.execution_generation)? else {
        return Ok(Err(LeaseRefusal::NotAdmitted));
    };
    if admission.execution != renewal.execution
        || admission.permit_id != renewal.permit_id
        || admission.admission != renewal.admission
        || admission.required_revocation != renewal.required_revocation
    {
        return Ok(Err(LeaseRefusal::ExecutionMismatch));
    }
    if reader.get(&RecordKey::LeasePermit(renewal.permit_id))?
        != Some(Record::LeaseExecution(
            renewal.execution.execution_generation,
        ))
    {
        return Err(StoreError::Corrupt);
    }
    if admission.roster != renewal.roster
        || admission.voter_keys_digest != renewal.voter_keys_digest
    {
        return Ok(Err(LeaseRefusal::RosterMismatch));
    }
    check_admission(reader, &admission)
}

use crate::ProjectScope;

/// The lease ID is the non-reusable generation of this request's environment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseScope {
    pub project: ProjectScope,
    pub request_id: Uuid,
    pub lease_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseTarget {
    pub scope: LeaseScope,
    pub node: NodeActor,
}

/// Diagnostic outcomes restricted to the authenticated bulk capability hop.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkLeaseRefusal {
    WrongTenant,
    WrongExecution,
    StaleIncarnation,
    Expired,
    Revoked,
    Fenced,
    ControlAuthorityRevoked,
    TargetUnavailable,
}
