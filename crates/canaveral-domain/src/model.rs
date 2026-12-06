use crate::{Fingerprint, PasswordHash, Verifier};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type Timestamp = u64;
pub type Version = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectScope {
    pub organisation_id: Uuid,
    pub project_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Collection {
    Nodes,
    Organisations,
    OrganisationMembers { organisation_id: Uuid },
    Projects { organisation_id: Uuid },
    ProjectMembers { project: ProjectScope },
    ProjectKeys { project: ProjectScope },
    SetupCredentials { organisation_id: Uuid },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Object {
    pub collection: Collection,
    pub id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganisationRole {
    Owner,
    Member,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectRole {
    Owner,
    Member,
    Viewer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum KeyAction {
    #[serde(rename = "project:read")]
    ProjectRead,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganisationState {
    Active,
    Disabled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerSetup {
    Pending,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPlatform {
    Macos,
    Linux,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInventory {
    pub platform: HostPlatform,
    pub architecture: String,
    pub logical_cpus: u32,
    pub memory_bytes: u64,
    pub reported_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<DiskInventory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtualisation: Option<VirtualisationInventory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<NodeHealth>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskInventory {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualisationInventory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kvm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apple_virtualization: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHealth {
    pub healthy: bool,
    pub reported_at: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Installation {
    pub id: Uuid,
    pub name: String,
    pub created_at: Timestamp,
    pub version: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub id: Uuid,
    pub name: String,
    pub created_at: Timestamp,
    pub version: Version,
    pub inventory: NodeInventory,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Organisation {
    pub id: Uuid,
    pub name: String,
    pub state: OrganisationState,
    pub created_at: Timestamp,
    pub version: Version,
    pub member_count: u64,
    pub project_count: u64,
    pub owner_setup: OwnerSetup,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganisationProjection {
    pub id: Uuid,
    pub name: String,
    pub state: OrganisationState,
    pub created_at: Timestamp,
    pub member_count: u64,
    pub project_count: u64,
    pub owner_setup: OwnerSetup,
}

impl From<Organisation> for OrganisationProjection {
    fn from(org: Organisation) -> Self {
        Self {
            id: org.id,
            name: org.name,
            state: org.state,
            created_at: org.created_at,
            member_count: org.member_count,
            project_count: org.project_count,
            owner_setup: org.owner_setup,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganisationMember {
    pub id: Uuid,
    pub organisation_id: Uuid,
    pub account_id: Option<Uuid>,
    /// Filled on views, outcomes and watch upserts. Absent in member records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub role: OrganisationRole,
    pub created_at: Timestamp,
    pub version: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: Uuid,
    pub project: ProjectScope,
    pub name: String,
    pub created_at: Timestamp,
    pub version: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMember {
    pub id: Uuid,
    pub project: ProjectScope,
    pub organisation_member_id: Uuid,
    /// Filled on views, outcomes and watch upserts. Absent in grant records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub role: ProjectRole,
    pub created_at: Timestamp,
    pub version: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectKey {
    pub id: Uuid,
    pub project: ProjectScope,
    pub name: String,
    pub actions: Vec<KeyAction>,
    pub created_at: Timestamp,
    pub version: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupAudit {
    pub id: Uuid,
    pub organisation_id: Uuid,
    pub member_id: Uuid,
    pub created_by: Uuid,
    pub redeemed_by: Option<Uuid>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub redeemed_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub version: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: Uuid,
    pub display_name: String,
    pub operator: bool,
    pub created_at: Timestamp,
    pub version: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: Uuid,
    pub account_id: Uuid,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Resource {
    Installation(Installation),
    Node(Node),
    Organisation(Organisation),
    OrganisationMember(OrganisationMember),
    Project(Project),
    ProjectMember(ProjectMember),
    ProjectKey(ProjectKey),
    SetupAudit(SetupAudit),
    Account(Account),
}

impl Resource {
    pub fn version(&self) -> Version {
        match self {
            Self::Installation(value) => value.version,
            Self::Node(value) => value.version,
            Self::Organisation(value) => value.version,
            Self::OrganisationMember(value) => value.version,
            Self::Project(value) => value.version,
            Self::ProjectMember(value) => value.version,
            Self::ProjectKey(value) => value.version,
            Self::SetupAudit(value) => value.version,
            Self::Account(value) => value.version,
        }
    }

    pub(crate) fn set_version(&mut self, version: Version) {
        match self {
            Self::Installation(value) => value.version = version,
            Self::Node(value) => value.version = version,
            Self::Organisation(value) => value.version = version,
            Self::OrganisationMember(value) => value.version = version,
            Self::Project(value) => value.version = version,
            Self::ProjectMember(value) => value.version = version,
            Self::ProjectKey(value) => value.version = version,
            Self::SetupAudit(value) => value.version = version,
            Self::Account(value) => value.version = version,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "verifier", rename_all = "snake_case")]
pub enum Actor {
    Anonymous,
    Session(Verifier),
    ProjectKey(Verifier),
    Setup(Verifier),
    Internal,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupGrant {
    pub id: Uuid,
    pub verifier: Verifier,
    pub expires_at: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Mutation {
    Initialise {
        installation_id: Uuid,
        node_id: Uuid,
        installation_name: String,
        node_name: String,
        inventory: NodeInventory,
        operator_setup: SetupGrant,
    },
    RefreshOperatorSetup {
        setup: SetupGrant,
    },
    ReportInventory {
        node_id: Uuid,
        inventory: NodeInventory,
    },
    EditInstallation {
        name: String,
    },
    EditNode {
        node_id: Uuid,
        name: String,
    },
    CreateOrganisation {
        organisation_id: Uuid,
        name: String,
        first_owner_id: Uuid,
        setup: Option<SetupGrant>,
    },
    EditOrganisation {
        organisation_id: Uuid,
        state: OrganisationState,
    },
    CreateOrganisationMember {
        organisation_id: Uuid,
        member_id: Uuid,
        role: OrganisationRole,
        setup: SetupGrant,
    },
    EditOrganisationMember {
        organisation_id: Uuid,
        member_id: Uuid,
        role: OrganisationRole,
    },
    IssueSetup {
        organisation_id: Uuid,
        member_id: Uuid,
        setup: SetupGrant,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    IssueFirstOwnerSetup {
        organisation_id: Uuid,
        setup: SetupGrant,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    CreateProject {
        project: ProjectScope,
        name: String,
        first_owner_id: Uuid,
    },
    EditProject {
        project: ProjectScope,
        name: String,
    },
    CreateProjectMember {
        project: ProjectScope,
        member_id: Uuid,
        organisation_member_id: Uuid,
        role: ProjectRole,
    },
    EditProjectMember {
        project: ProjectScope,
        member_id: Uuid,
        role: ProjectRole,
    },
    CreateProjectKey {
        project: ProjectScope,
        key_id: Uuid,
        name: String,
        actions: Vec<KeyAction>,
        verifier: Verifier,
    },
    Delete {
        object: Object,
    },
    EditMe {
        display_name: String,
    },
    RedeemSetup {
        account_id: Uuid,
        display_name: String,
        password: PasswordHash,
    },
    AcceptSetup {
        verifier: Verifier,
    },
    SignIn {
        account_id: Uuid,
        checked_version: Version,
        session_id: Uuid,
        verifier: Verifier,
        expires_at: Timestamp,
    },
    SignOut,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: Uuid,
    pub fingerprint: Fingerprint,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandV1 {
    pub actor: Actor,
    pub at: Timestamp,
    pub operation: Option<Operation>,
    pub if_match: Option<Version>,
    pub mutation: Mutation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "version", content = "command")]
pub enum Command {
    #[serde(rename = "1")]
    V1(CommandV1),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Applied {
    Resource(Resource),
    Session(Session),
    Empty,
    Rejected(ErrorCode),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "version", content = "outcome")]
pub enum Outcome {
    #[serde(rename = "1")]
    V1(Applied),
}

macro_rules! errors {
    ($($name:ident => ($code:literal, $status:literal, $title:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
        pub enum ErrorCode { $( #[serde(rename = $code)] $name, )+ }
        impl ErrorCode {
            pub const ALL: &'static [Self] = &[$(Self::$name,)+];
            pub const fn code(self) -> &'static str { match self { $(Self::$name => $code,)+ } }
            pub const fn status(self) -> u16 { match self { $(Self::$name => $status,)+ } }
            pub const fn title(self) -> &'static str { match self { $(Self::$name => $title,)+ } }
        }
    };
}

errors! {
    InvalidRequest => ("invalid_request", 400, "Invalid request"),
    Unauthenticated => ("unauthenticated", 401, "Authentication required"),
    InvalidCredentials => ("invalid_credentials", 401, "Invalid credentials"),
    Forbidden => ("forbidden", 403, "Forbidden"),
    OriginRejected => ("origin_rejected", 403, "Origin rejected"),
    NotFound => ("not_found", 404, "Not found"),
    MethodNotAllowed => ("method_not_allowed", 405, "Method not allowed"),
    RequestTimeout => ("request_timeout", 408, "Request timeout"),
    OperationConflict => ("operation_conflict", 409, "Operation ID already used for different intent"),
    AlreadyExists => ("already_exists", 409, "Resource already exists"),
    FirstOwnerSetupComplete => ("first_owner_setup_complete", 409, "First owner setup is complete"),
    ParentNotEmpty => ("parent_not_empty", 409, "Parent has remaining children"),
    MembershipFanoutExceeded => ("membership_fanout_exceeded", 409, "Too many member rows to rename in one operation"),
    LastOwner => ("last_owner", 409, "At least one owner is required"),
    CursorExpired => ("cursor_expired", 410, "Cursor expired"),
    VersionConflict => ("version_conflict", 412, "Resource version changed"),
    PayloadTooLarge => ("payload_too_large", 413, "Request body too large"),
    UnsupportedMediaType => ("unsupported_media_type", 415, "Unsupported media type"),
    UpgradeRequired => ("upgrade_required", 426, "WebSocket upgrade required"),
    PreconditionRequired => ("precondition_required", 428, "If-Match required"),
    ReceiptQuotaExceeded => ("receipt_quota_exceeded", 429, "Operation receipt quota reached"),
    RateLimited => ("rate_limited", 429, "Too many requests"),
    Internal => ("internal", 500, "Internal error"),
    Unavailable => ("unavailable", 503, "Store unavailable"),
}

/// Safe RFC 9457 body. Adapters return the same representation for all 404s.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Problem {
    #[serde(rename = "type")]
    pub type_uri: String,
    pub title: &'static str,
    pub status: u16,
    pub code: ErrorCode,
}

impl From<ErrorCode> for Problem {
    fn from(code: ErrorCode) -> Self {
        Self {
            type_uri: format!("urn:canaveral:problem:{}", code.code()),
            title: code.title(),
            status: code.status(),
            code,
        }
    }
}
