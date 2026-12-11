use crate::{NodeActor, ProjectScope};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
