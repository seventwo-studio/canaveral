use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
enum Owner {
    Account(Uuid),
    ProjectKey(Object),
}

impl Owner {
    fn of(identity: Identity) -> Option<Self> {
        match identity {
            Identity::Person { account, .. } => Some(Self::Account(account)),
            Identity::Key { object, .. } => Some(Self::ProjectKey(object)),
            _ => None,
        }
    }

    fn check_access(self, reader: &impl Reader, project: ProjectScope) -> Decision<()> {
        let identity = match self {
            Self::Account(account) => Identity::Person {
                account,
                operator: false,
            },
            Self::ProjectKey(object) => match object_resource(reader, object)? {
                Some(Resource::ProjectKey(key)) => Identity::Key {
                    object,
                    read: false,
                    ephemeral_use: key.actions.contains(&KeyAction::EphemeralUse),
                    permanent_write: false,
                },
                None => return Err(ErrorCode::NotFound.into()),
                _ => return Err(StoreError::Corrupt.into()),
            },
        };
        match check(
            reader,
            identity,
            Action::UseEphemeral,
            Target::Project(project),
        ) {
            Err(Failure::Rejected(_)) => Err(ErrorCode::NotFound.into()),
            result => result,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseCredential {
    owner: Owner,
    /// The request generation this record was registered for. A request ID
    /// and a lease ID can both be reused by a later generation.
    generation: u64,
    issued: Option<Issued>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Issued {
    lease_id: Uuid,
    verifier: Verifier,
}

fn object(scope: LeaseScope) -> Object {
    obj(
        Collection::Ephemeral {
            project: scope.project,
        },
        scope.request_id,
    )
}

fn credential(reader: &impl Reader, object: Object) -> Decision<LeaseCredential> {
    match reader.get(&RecordKey::LeaseCredential(object))? {
        Some(Record::LeaseCredential(value)) => Ok(value),
        None | Some(Record::Pruned) => Err(ErrorCode::NotFound.into()),
        _ => Err(StoreError::Corrupt.into()),
    }
}

pub(super) fn register(plan: &mut Plan, object: Object, identity: Identity, generation: u64) {
    if let Some(owner) = Owner::of(identity) {
        plan.put(
            RecordKey::LeaseCredential(object),
            Record::LeaseCredential(LeaseCredential {
                owner,
                generation,
                issued: None,
            }),
        );
    }
}

pub(super) fn remove(plan: &mut Plan, object: Object) {
    plan.put(RecordKey::LeaseCredential(object), Record::Pruned);
}

fn live(
    reader: &impl Reader,
    at: Timestamp,
    scope: LeaseScope,
    generation: u64,
) -> Decision<(EphemeralState, EphemeralLease)> {
    if !organisation(reader, scope.project.organisation_id)?
        .is_some_and(|org| org.state == OrganisationState::Active)
        || object_resource(reader, project_object(scope.project))?.is_none()
    {
        return Err(ErrorCode::NotFound.into());
    }
    let Some(Resource::Ephemeral(request)) = object_resource(reader, object(scope))? else {
        return Err(ErrorCode::NotFound.into());
    };
    if request.generation != generation {
        return Err(ErrorCode::NotFound.into());
    }
    let lease = request.lease.filter(|lease| {
        lease.id == scope.lease_id
            && !lease.fenced
            && lease.ended_as.is_none()
            && at < lease.deadline
            && lease.notice_deadline.is_none_or(|deadline| at < deadline)
    });
    let lease = lease
        .filter(|_| request.state.running())
        .ok_or(ErrorCode::NotFound)?;
    Ok((request.state, lease))
}

pub(super) fn previous(
    reader: &impl Reader,
    identity: Identity,
    scope: LeaseScope,
) -> Decision<Option<Fingerprint>> {
    let credential = credential(reader, object(scope))?;
    if Owner::of(identity) != Some(credential.owner) {
        return Err(ErrorCode::NotFound.into());
    }
    Ok(credential
        .issued
        .filter(|issued| issued.lease_id == scope.lease_id)
        .map(verifier_fingerprint))
}

fn verifier_fingerprint(issued: Issued) -> Fingerprint {
    Fingerprint::of(issued.verifier.as_bytes())
}

fn claimable(
    reader: &impl Reader,
    identity: Identity,
    at: Timestamp,
    scope: LeaseScope,
) -> Decision<LeaseCredential> {
    let credential = credential(reader, object(scope))?;
    if Owner::of(identity) != Some(credential.owner) {
        return Err(ErrorCode::NotFound.into());
    }
    live(reader, at, scope, credential.generation)?;
    Ok(credential)
}

pub(super) fn issue(
    reader: &impl Reader,
    identity: Identity,
    at: Timestamp,
    scope: LeaseScope,
    generation: u64,
    previous: Option<Fingerprint>,
    verifier: Verifier,
) -> Decision<Plan> {
    let mut credential = claimable(reader, identity, at, scope)?;
    // As for cancel, renew and release, a claim for another generation of
    // this request ID changes nothing.
    if credential.generation != generation {
        return Err(ErrorCode::EphemeralTransition.into());
    }
    if credential.issued.is_some() {
        return Err(ErrorCode::LeaseKeyAlreadyIssued.into());
    }
    if previous.is_some() {
        return Err(ErrorCode::LeaseKeyClaimRaced.into());
    }
    credential.issued = Some(Issued {
        lease_id: scope.lease_id,
        verifier,
    });
    let mut plan = Plan::new(Applied::Empty);
    plan.put(
        RecordKey::LeaseCredential(object(scope)),
        Record::LeaseCredential(credential),
    );
    Ok(plan)
}

pub(super) fn replay(
    reader: &impl Reader,
    identity: Identity,
    at: Timestamp,
    scope: LeaseScope,
    generation: u64,
    previous: Option<Fingerprint>,
) -> Decision<Outcome> {
    // A claim whose generation has ended has no key left to report on.
    let issued = Some(claimable(reader, identity, at, scope)?)
        .filter(|credential| credential.generation == generation)
        .and_then(|credential| credential.issued)
        .filter(|issued| issued.lease_id == scope.lease_id)
        .ok_or(ErrorCode::NotFound)?;
    if Some(verifier_fingerprint(issued)) != previous {
        return Err(ErrorCode::LeaseKeyClaimRaced.into());
    }
    Err(ErrorCode::LeaseKeyAlreadyIssued.into())
}

pub(super) fn check_key(
    reader: &impl Reader,
    at: Timestamp,
    scope: LeaseScope,
    verifier: Verifier,
    lifecycle: bool,
) -> Decision<LeaseTarget> {
    let record = credential(reader, object(scope))?;
    if !record
        .issued
        .is_some_and(|key| key.lease_id == scope.lease_id && key.verifier.matches(verifier))
    {
        return Err(ErrorCode::NotFound.into());
    }
    let (state, lease) = live(reader, at, scope, record.generation)?;
    record.owner.check_access(reader, scope.project)?;
    if lifecycle && lease.notice_deadline.is_some() {
        return Err(ErrorCode::CapabilityLeaseEnded.into());
    }
    if state != EphemeralState::Ready && lease.notice_from != Some(EphemeralState::Ready) {
        return Err(ErrorCode::CapabilityUnavailable.into());
    }
    let node = match mutation::current_node(reader, lease.node) {
        Err(Failure::Rejected(_)) => return Err(ErrorCode::NotFound.into()),
        result => result?,
    };
    if node.cluster.placement.fenced || node.cluster.state != NodeState::Active {
        return Err(ErrorCode::NotFound.into());
    }
    Ok(LeaseTarget {
        scope,
        node: lease.node,
    })
}

pub(super) fn check_bulk(
    reader: &impl Reader,
    at: Timestamp,
    control: NodeActor,
    target: LeaseTarget,
    verifier: Verifier,
) -> Decision<Result<Timestamp, BulkLeaseRefusal>> {
    use BulkLeaseRefusal::*;
    let control = match mutation::current_node(reader, control) {
        Ok(node) => node,
        Err(Failure::Rejected(_)) => return Ok(Err(ControlAuthorityRevoked)),
        Err(error) => return Err(error),
    };
    if control.cluster.state != NodeState::Active
        || !control.cluster.roles.control
        || control.cluster.placement.fenced
        || control.cluster.identity.enrolment_public_key.is_none()
    {
        return Ok(Err(ControlAuthorityRevoked));
    }

    let scope = target.scope;
    if !organisation(reader, scope.project.organisation_id)?
        .is_some_and(|org| org.state == OrganisationState::Active)
        || object_resource(reader, project_object(scope.project))?.is_none()
    {
        return Ok(Err(WrongTenant));
    }
    let Some(Resource::Ephemeral(request)) = object_resource(reader, object(scope))? else {
        return Ok(Err(WrongTenant));
    };
    let Some(lease) = request.lease.filter(|lease| lease.id == scope.lease_id) else {
        return Ok(Err(WrongExecution));
    };
    let credential = match credential(reader, object(scope)) {
        Ok(credential) => credential,
        Err(Failure::Rejected(_)) => return Ok(Err(Revoked)),
        Err(error) => return Err(error),
    };
    if request.generation != credential.generation
        || !credential.issued.is_some_and(|issued| {
            issued.lease_id == scope.lease_id && issued.verifier.matches(verifier)
        })
    {
        return Ok(Err(Revoked));
    }
    match credential.owner.check_access(reader, scope.project) {
        Ok(()) => {}
        Err(Failure::Rejected(_)) => return Ok(Err(Revoked)),
        Err(error) => return Err(error),
    }
    if lease.node.node_id != target.node.node_id {
        return Ok(Err(WrongExecution));
    }
    if lease.node.incarnation != target.node.incarnation {
        return Ok(Err(StaleIncarnation));
    }
    let node = match mutation::current_node(reader, target.node) {
        Ok(node) => node,
        Err(Failure::Rejected(_)) => return Ok(Err(StaleIncarnation)),
        Err(error) => return Err(error),
    };
    if lease.fenced || node.cluster.placement.fenced {
        return Ok(Err(Fenced));
    }
    let deadline = lease
        .deadline
        .min(lease.notice_deadline.unwrap_or(lease.deadline));
    if at >= deadline {
        return Ok(Err(Expired));
    }
    if lease.ended_as.is_some()
        || !request.state.running()
        || node.cluster.state != NodeState::Active
        || node.cluster.identity.enrolment_public_key.is_none()
        || node.cluster.roles.host.is_empty()
    {
        return Ok(Err(Revoked));
    }
    if request.state != EphemeralState::Ready && lease.notice_from != Some(EphemeralState::Ready) {
        return Ok(Err(TargetUnavailable));
    }
    Ok(Ok(deadline))
}

/// Every lease-key record belongs to the live generation it was registered
/// for: a waiting or running request of that generation, and an issued key
/// names that request's current lease. Ending a request removes its record.
#[cfg(any(test, feature = "testing"))]
pub(super) fn check_invariants(tx: &crate::store::MemoryTransaction) -> Result<(), String> {
    for (key, row) in tx.rows() {
        let (RecordKey::LeaseCredential(object), row) = (key, row) else {
            continue;
        };
        let credential = match row {
            Record::LeaseCredential(credential) => credential,
            Record::Pruned => continue,
            other => return Err(format!("lease key {object:?} holds {other:?}")),
        };
        let request = match object_resource(tx, *object).map_err(|e| format!("{e:?}"))? {
            Some(Resource::Ephemeral(request)) => request,
            other => return Err(format!("lease key {object:?} names {other:?}")),
        };
        if request.generation != credential.generation
            || !(request.state == EphemeralState::Waiting || request.state.running())
        {
            return Err(format!(
                "lease key {object:?} outlived generation {}",
                credential.generation
            ));
        }
        if let Some(issued) = credential.issued {
            if !request.state.running()
                || request
                    .lease
                    .is_none_or(|lease| lease.id != issued.lease_id)
            {
                return Err(format!("lease key {object:?} names another lease"));
            }
        }
    }
    Ok(())
}
