use crate::*;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

impl Resource {
    /// List items include the optimistic concurrency version when needed.
    pub fn api_list_body(&self) -> serde_json::Result<Value> {
        let mut body = self.api_body()?;
        if let Self::Organisation(value) = self {
            body["version"] = value.version.into();
        }
        Ok(body)
    }

    /// Wire representation used by the API, without the replicated enum tag.
    pub fn api_body(&self) -> serde_json::Result<Value> {
        match self {
            Self::Installation(value) => serde_json::to_value(value),
            Self::Node(value) => {
                let mut body = serde_json::to_value(value)?;
                body["cluster"]["reservationLimit"] = MAX_NODE_RESERVATIONS.into();
                Ok(body)
            }
            Self::NodeDefaults(value) => serde_json::to_value(value),
            Self::JoinToken(value) => serde_json::to_value(value),
            Self::Permanent(value) => serde_json::to_value(value),
            Self::Volume(value) => serde_json::to_value(value),
            Self::Ephemeral(value) => {
                let mut body = serde_json::to_value(value)?;
                let object = body.as_object_mut().expect("ephemeral request object");
                object.remove("sequence");
                object.remove("submittedTurn");
                if let Some(lease) = object.get_mut("lease").and_then(Value::as_object_mut) {
                    lease.remove("node");
                    lease.remove("noticeFrom");
                    lease.remove("noticeHold");
                }
                Ok(body)
            }
            Self::Organisation(value) => {
                serde_json::to_value(OrganisationProjection::from(value.clone()))
            }
            Self::OrganisationMember(value) => {
                let mut body = serde_json::to_value(value)?;
                body["displayName"] = serde_json::to_value(&value.display_name)?;
                Ok(body)
            }
            Self::Project(value) => serde_json::to_value(value),
            Self::ProjectMember(value) => serde_json::to_value(value),
            Self::ProjectKey(value) => serde_json::to_value(value),
            Self::SetupAudit(value) => serde_json::to_value(value),
            Self::Account(value) => serde_json::to_value(value),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatchRefusal {
    Unauthenticated,
    NoAccess,
    CursorExpired,
    StoreUnavailable,
}

impl WatchRefusal {
    pub const fn close_code(self) -> u16 {
        match self {
            Self::Unauthenticated => 4401,
            Self::NoAccess => 4403,
            Self::CursorExpired => 4409,
            Self::StoreUnavailable => 1013,
        }
    }

    pub const fn error_code(self) -> ErrorCode {
        match self {
            Self::Unauthenticated => ErrorCode::Unauthenticated,
            Self::NoAccess => ErrorCode::Forbidden,
            Self::CursorExpired => ErrorCode::CursorExpired,
            Self::StoreUnavailable => ErrorCode::Unavailable,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WatchMessage {
    version: u8,
    #[serde(flatten)]
    frame: Frame,
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Frame {
    Upsert {
        cursor: String,
        subject: WireSubject,
        resource_version: Version,
        resource: Value,
    },
    Delete {
        cursor: String,
        subject: WireSubject,
        resource_version: Version,
    },
    Checkpoint {
        cursor: String,
    },
    Problem {
        problem: Problem,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireSubject {
    kind: &'static str,
    id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    organisation_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<Uuid>,
}

impl WatchMessage {
    pub fn checkpoint(sealed_cursor: String) -> Self {
        Self::v1(Frame::Checkpoint {
            cursor: sealed_cursor,
        })
    }

    pub fn problem(refusal: WatchRefusal) -> Self {
        Self::v1(Frame::Problem {
            problem: refusal.error_code().into(),
        })
    }

    /// The caller provides a sealed wire cursor. An internal subject has no frame.
    pub fn change(record: ChangeRecord, sealed_cursor: String) -> serde_json::Result<Option<Self>> {
        let subject = match record.subject {
            Subject::Account(_) => return Ok(None),
            Subject::Installation => match &record.change {
                Change::Upsert {
                    resource: Resource::Installation(value),
                } => WireSubject {
                    kind: "installation",
                    id: value.id,
                    organisation_id: None,
                    project_id: None,
                },
                _ => return Ok(None),
            },
            Subject::Object(object) => WireSubject::from(object),
        };
        let frame = match record.change {
            // The store filters and projects this internal change before delivery.
            Change::OwnerSetupCompleted { .. } => return Ok(None),
            Change::Upsert { resource } => Frame::Upsert {
                cursor: sealed_cursor,
                subject,
                resource_version: resource.version(),
                resource: resource.api_body()?,
            },
            Change::Delete { version } => Frame::Delete {
                cursor: sealed_cursor,
                subject,
                resource_version: version,
            },
        };
        Ok(Some(Self::v1(frame)))
    }

    fn v1(frame: Frame) -> Self {
        Self { version: 1, frame }
    }
}

impl From<Object> for WireSubject {
    fn from(object: Object) -> Self {
        let kind = match object.collection {
            Collection::Nodes => "node",
            Collection::JoinTokens => "join_token",
            Collection::Volumes { .. } => "volume",
            Collection::Permanent {
                resource_kind: kind,
                ..
            } => match kind {
                PermanentKind::Vm => "vm",
                PermanentKind::Service => "service",
                PermanentKind::Route => "route",
            },
            Collection::Ephemeral { .. } => "ephemeral",
            Collection::LiveVolumes { .. }
            | Collection::VolumeReferences { .. }
            | Collection::VolumeEngineFloors { .. }
            | Collection::PermanentLive { .. }
            | Collection::PermanentRuns { .. }
            | Collection::PermanentReconcile
            | Collection::HostnameReconcile
            | Collection::EphemeralWaiting => {
                unreachable!("internal row has no watch subject")
            }
            Collection::EphemeralHoldDeadline
            | Collection::EphemeralTerminal
            | Collection::EphemeralRank { .. }
            | Collection::EphemeralShapes { .. }
            | Collection::EphemeralShapeQueue { .. }
            | Collection::EphemeralPriority { .. } => {
                unreachable!("internal queue row has no watch subject")
            }
            Collection::Organisations => "organisation",
            Collection::OrganisationMembers { .. } => "organisation_member",
            Collection::Projects { .. } => "project",
            Collection::ProjectMembers { .. } => "project_member",
            Collection::ProjectKeys { .. } => "project_key",
            Collection::SetupCredentials { .. } => "setup_audit",
        };
        let project_id = match object.collection {
            Collection::Projects { .. } => Some(object.id),
            collection => collection.project().map(|project| project.project_id),
        };
        Self {
            kind,
            id: object.id,
            organisation_id: object.collection.organisation(),
            project_id,
        }
    }
}
