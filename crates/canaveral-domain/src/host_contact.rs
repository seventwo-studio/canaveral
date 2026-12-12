use crate::{
    Collection, ErrorCode, NodeActor, NodeState, Object, Reader, Record, RecordKey, Resource,
    StorageResult, StoreError, Subject, Timestamp, Version,
};
use serde::{Deserialize, Serialize};

const MIN_INTERVAL: Timestamp = 5;

/// The applied revision belongs to one enrolled incarnation. The timestamp is
/// assigned by the receiving controller and limits updates. It grants no lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostContact {
    pub node: NodeActor,
    pub revision: Version,
    pub last_report_at: Option<Timestamp>,
}

pub(crate) fn read(reader: &dyn Reader, node: NodeActor) -> StorageResult<Option<HostContact>> {
    match reader.get(&RecordKey::HostContact(node.node_id))? {
        Some(Record::HostContact(contact)) if contact.node.node_id == node.node_id => {
            Ok((contact.node == node).then_some(contact))
        }
        None => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

pub(crate) fn observe(
    reader: &dyn Reader,
    node: NodeActor,
    report: Option<(Version, Timestamp)>,
) -> StorageResult<Result<HostContact, ErrorCode>> {
    let Some(Record::Resource(Resource::Node(current))) =
        reader.get(&RecordKey::Subject(Subject::Object(Object {
            collection: Collection::Nodes,
            id: node.node_id,
        })))?
    else {
        return Ok(Err(ErrorCode::NotFound));
    };
    if current.cluster.incarnation != node.incarnation
        || current.cluster.state != NodeState::Active
        || current.cluster.roles.host.is_empty()
        || current.cluster.placement.fenced
    {
        return Ok(Err(ErrorCode::Forbidden));
    }
    let previous = read(reader, node)?;
    let revision = previous.map_or(0, |contact| contact.revision);
    let mut last_report_at = previous.and_then(|contact| contact.last_report_at);
    if let Some((expected, at)) = report {
        if expected != revision {
            return Ok(Err(ErrorCode::VersionConflict));
        }
        // A controller change or a backwards clock step starts a new interval.
        // The revision check above still rejects replayed observations.
        if last_report_at
            .and_then(|last| at.checked_sub(last))
            .is_some_and(|elapsed| elapsed < MIN_INTERVAL)
        {
            return Ok(Err(ErrorCode::RateLimited));
        }
        last_report_at = Some(at);
    }
    Ok(Ok(HostContact {
        node,
        revision: revision.checked_add(1).ok_or(StoreError::Corrupt)?,
        last_report_at,
    }))
}
