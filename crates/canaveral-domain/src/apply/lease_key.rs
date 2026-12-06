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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseCredential {
    owner: Owner,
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

pub(super) fn register(plan: &mut Plan, object: Object, identity: Identity) {
    if let Some(owner) = Owner::of(identity) {
        plan.put(
            RecordKey::LeaseCredential(object),
            Record::LeaseCredential(LeaseCredential {
                owner,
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

pub(super) fn issue(
    reader: &impl Reader,
    identity: Identity,
    at: Timestamp,
    scope: LeaseScope,
    previous: Option<Fingerprint>,
    verifier: Verifier,
) -> Decision<Plan> {
    prepare_issue(reader, identity, at, scope, previous, verifier, false)
}

pub(super) fn replay(
    tx: &mut impl Transaction,
    identity: Identity,
    at: Timestamp,
    scope: LeaseScope,
    previous: Option<Fingerprint>,
    verifier: Verifier,
) -> Decision<Outcome> {
    let plan = prepare_issue(tx, identity, at, scope, previous, verifier, true)?;
    for (key, value) in plan.writes {
        tx.put(key, value)?;
    }
    Ok(plan.outcome.into())
}

fn prepare_issue(
    reader: &impl Reader,
    identity: Identity,
    at: Timestamp,
    scope: LeaseScope,
    previous: Option<Fingerprint>,
    verifier: Verifier,
    replay: bool,
) -> Decision<Plan> {
    let object = object(scope);
    let mut credential = credential(reader, object)?;
    if Owner::of(identity) != Some(credential.owner) {
        return Err(ErrorCode::NotFound.into());
    }
    live(reader, at, scope)?;
    match credential.issued {
        Some(issued) if replay && issued.lease_id == scope.lease_id => {}
        Some(_) if !replay => return Err(ErrorCode::LeaseKeyAlreadyIssued.into()),
        None if !replay => {}
        _ => return Err(ErrorCode::NotFound.into()),
    }
    if credential.issued.map(verifier_fingerprint) != previous {
        return Err(ErrorCode::LeaseKeyClaimRaced.into());
    }
    credential.issued = Some(Issued {
        lease_id: scope.lease_id,
        verifier,
    });
    let mut plan = Plan::new(Applied::Empty);
    plan.put(
        RecordKey::LeaseCredential(object),
        Record::LeaseCredential(credential),
    );
    Ok(plan)
}

pub(super) fn check_key(
    reader: &impl Reader,
    at: Timestamp,
    scope: LeaseScope,
    verifier: Verifier,
) -> Decision<LeaseTarget> {
    let record = credential(reader, object(scope))?;
    if !record
        .issued
        .is_some_and(|key| key.lease_id == scope.lease_id && key.verifier.matches(verifier))
    {
        return Err(ErrorCode::NotFound.into());
    }
    let (state, lease) = live(reader, at, scope)?;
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
