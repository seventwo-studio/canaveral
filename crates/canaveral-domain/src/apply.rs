use crate::{routes::*, *};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod ephemeral;
mod lease_key;
pub use lease_key::LeaseCredential;
mod hostname;
mod ingress;
mod maintenance;
mod mutation;
mod permanent;
mod project_endpoints;
mod project_network;
mod remote_service;
mod storage;
pub use maintenance::{
    Maintenance, PruneTarget, ReceiptQueue, PRUNE_LIMIT, RECEIPT_QUOTA, RECEIPT_REPLAY_WINDOW,
};
use mutation::{mutation_access, prepare, Plan};

pub fn ingress_limits(reader: &impl Reader) -> StorageResult<IngressLimits> {
    ingress::limits(reader)
}
pub use project_network::{
    committed_host_networks, committed_project_network, disjoint_workload_range,
    host_project_networks, project_member_address, routed_project_slices, HostProjectNetwork,
    ProjectNetwork, ProjectNetworkSlice, RetiredProjectAddress, MAX_HOST_PROJECT_NETWORKS,
};
pub(crate) use remote_service::committed_container_work;

/// Keys define the storage indexes. Scoped IDs are always looked up with their
/// complete collection key. Credential indexes are internal and never enumerated.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RecordKey {
    HostnameLimits,
    SharedWebListeners(Uuid),
    SharedWebPort(u16),
    HostnameClaim(Object),
    HostnameOrder(Object, Version),
    HostnameCertificate(Object, Version),
    HostnameCertificateMaterial(Object, Version),
    HostnameAcmeAccount(AcmeEnvironment),
    HostnameWrappingKey,
    HostnameOwner(String),
    HostnameEpoch(String),
    HostnameEpochMaintenance,
    HostnameEpochPruneQueue(u64),
    ProjectHostnames(ProjectScope),
    NodeHostnames(NodeActor),
    NodeHostnameRoutes(NodeActor),
    NodeHostnameChallenges(NodeActor),
    HostnameOrders(Option<ProjectScope>),
    IngressLimits,
    IngressAddresses(NodeActor),
    IngressPlatform(NodeActor),
    IngressDelegation(ProjectScope),
    IngressPermission(Object),
    IngressClaim(Object),
    IngressPort(u16),
    IngressProject(ProjectScope),
    IngressNode(NodeActor),
    IngressSequence,
    IngressFence(NodeActor),
    IngressFenceQueue,
    IngressFenceEntry(u64),
    IngressFenceMaintenanceIssue,
    IngressProjectionRevision(NodeActor),
    IngressBudget(ProjectScope),
    IngressObservation(Object, NodeActor),
    IngressReportedStates(NodeActor),
    IngressReportUntil(NodeActor),
    MeshPlacementAdmission(Uuid),
    ProjectNetworkSlots,
    ProjectNetwork(ProjectScope),
    ProjectNetworkHost(Uuid),
    ProjectNetworkSequence,
    PinnedServiceImages(Object),
    RemoteProgress(Object, u16),
    CapacityLedger(Uuid),
    AssignmentNode(Uuid),
    EphemeralAssignment(Uuid),
    LeaseCredential(Object),
    EphemeralPolicy(EphemeralScope),
    EphemeralCeiling(Uuid),
    PermanentUsage(EphemeralScope),
    PermanentPermit(Object, u16),
    PermanentPermitSequence,
    PermanentFence(NodeActor),
    PermanentDrain(NodeActor),
    PermanentRuns(Object),
    VolumeCopy(Object),
    VolumeCopyIdentity(Uuid),
    VolumeRecoveryAudit {
        actor: Uuid,
        operation_id: Uuid,
        object: Object,
        action: VolumeRecoveryAction,
        at: Timestamp,
    },
    VolumeFloorRevision(Uuid),
    ExecutionVolumes(Version),
    VolumeConsumerStopped(Version),
    VolumeUsage(EphemeralScope),
    VolumeOperationSequence(Uuid),
    PermanentRestart(Object, u16),
    ServiceReplicaSpan(Object),
    ServiceHealth(Version),
    ServiceRestartStreak(Object, u16),
    PermanentProtection(Object),
    PermanentExecutionFence(Version),
    AssignmentRevision(Uuid),
    PermanentReservation(Uuid),
    EphemeralUsage(EphemeralScope),
    EphemeralService(EphemeralScope),
    EphemeralQueue,
    EphemeralHistory(ProjectScope),
    EphemeralShapeCount(ProjectScope),
    EphemeralShapeId {
        project: ProjectScope,
        fit: String,
    },
    EphemeralRefusals(ProjectScope),
    /// The last generation a project assigned. Kept after the project is
    /// deleted so a re-created project never reuses a generation.
    EphemeralGeneration(ProjectScope),
    EphemeralHold(Uuid),
    EphemeralTrigger(Object),
    NodeDefaults,
    JoinVerifier(Verifier),
    JoinBinding(Uuid),
    Subject(Subject),
    OrganisationGrant(Uuid, Uuid),
    ProjectGrant(ProjectScope, Uuid),
    Password(Uuid),
    AccountMemberships(Uuid),
    MembershipRevision(Uuid, Uuid),
    OrganisationWatchRevision(Uuid, Uuid),
    ProjectWatchRevision(Uuid, ProjectScope),
    OrganisationRevision(Uuid),
    Session(Verifier),
    SessionId(Uuid, Uuid),
    BootstrapSetup,
    ProjectKey(Verifier),
    Setup(Verifier),
    PendingSetup(Object),
    Receipt(ReceiptKey),
    ReceiptQueue(ReceiptBudget),
    BudgetReceipt(ReceiptBudget, u64),
    Maintenance,
    PruneQueue(u64),
    SchedulerMaintenance,
    SchedulerPruneQueue(u64),
    HostContact(Uuid),
    LeaseAdmission(Uuid),
    LeasePermit(Version),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ReceiptPrincipal {
    Internal,
    Node(NodeActor),
    Join(Verifier),
    Account(Uuid),
    Session(Verifier),
    Setup(Verifier),
    ProjectKey(Verifier),
}

/// Accounting only. Receipt keys never include the budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ReceiptBudget {
    Ordinary(ReceiptPrincipal),
    Scheduler(NodeActor),
    Observation(NodeActor),
    Terminal(NodeActor),
}

/// Terminal commands record a one-time fact: a stop, a fence, a removal, or
/// capacity coming back (an ephemeral destroy or failure, an unassignment, a
/// withdrawn preemption hold). They are admitted whatever any budget holds.
/// Each fact can complete once, so each writes at most one receipt; a
/// redundant or refused one writes none. A fencing hold is terminal only
/// while it newly fences the node: changing a fenced node's drain flag is an
/// ordinary command, since it can repeat.
fn terminal(reader: &impl Reader, mutation: &Mutation) -> StorageResult<bool> {
    Ok(match mutation {
        Mutation::ReportPermanent { report, .. } => report.state == ReplicaState::Stopped,
        // An effect opens a dispatch, and its report consumes that dispatch.
        // Keep detach and delete available when the scheduler queue is full.
        Mutation::BeginVolumeOperation { operation, .. } => *operation != VolumeOperation::Observe,
        Mutation::ReportVolume { report, .. } => {
            !matches!(report.event, VolumeEvent::Observed { .. })
        }
        Mutation::ConfirmIngressWithdrawal { .. }
        | Mutation::Unassign { .. }
        | Mutation::FinishServiceScaleDown { .. }
        | Mutation::ConfirmPermanentRemoval { .. }
        | Mutation::FencePermanentExecution { .. }
        | Mutation::DestroyEphemeral { .. }
        | Mutation::FailEphemeral { .. }
        | Mutation::CancelEphemeralPreemption { .. } => true,
        Mutation::SetPlacementHold { node, hold, .. } if hold.fenced => {
            match mutation::current_node(reader, *node) {
                Ok(current) => !current.cluster.placement.fenced,
                Err(Failure::Rejected(_)) => false,
                Err(Failure::Store(error)) => return Err(error),
            }
        }
        _ => false,
    })
}

fn receipt_budget(
    reader: &impl Reader,
    principal: ReceiptPrincipal,
    mutation: &Mutation,
) -> StorageResult<ReceiptBudget> {
    let ReceiptPrincipal::Node(node) = principal else {
        return Ok(ReceiptBudget::Ordinary(principal));
    };
    Ok(match mutation {
        _ if terminal(reader, mutation)? => ReceiptBudget::Terminal(node),
        Mutation::BeginVolumeOperation {
            operation: VolumeOperation::Observe,
            ..
        }
        | Mutation::ReportVolume {
            report:
                VolumeReport {
                    event: VolumeEvent::Observed { .. },
                    ..
                },
            ..
        } => ReceiptBudget::Observation(node),
        Mutation::AllocateVolume { .. }
        | Mutation::GrantVolumeAttachments { .. }
        | Mutation::RefreshPermanentVolumes { .. } => ReceiptBudget::Scheduler(node),
        Mutation::ReportPermanent { .. }
        | Mutation::ReportServiceProbe { .. }
        | Mutation::RefreshServiceReadiness { .. }
        | Mutation::UpdatePermanentRun {
            update: PermanentRunUpdate::Observe(_),
            ..
        } => ReceiptBudget::Observation(node),
        Mutation::Assign { .. }
        | Mutation::AssignPermanent { .. }
        | Mutation::PermitPermanentReport { .. }
        | Mutation::SetPermanentProtection { .. }
        | Mutation::UpdatePermanentRun { .. } => ReceiptBudget::Scheduler(node),
        _ if ephemeral::internal_command(mutation) => ReceiptBudget::Scheduler(node),
        _ => ReceiptBudget::Ordinary(principal),
    })
}

/// Terminal permanent and cluster replies carry their recorded version.
/// The volume exchange replays the dispatch or its bounded volume reply.
fn compact(applied: Applied) -> Applied {
    match applied {
        reply @ Applied::Resource(Resource::Volume(_)) => reply,
        Applied::Resource(resource) => Applied::Recorded {
            version: resource.version(),
        },
        other => other,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptKey {
    pub principal: ReceiptPrincipal,
    pub method: String,
    pub path: String,
    pub operation_id: Uuid,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupRecord {
    pub expires_at: Timestamp,
    pub member: Option<Object>,
    pub audit: Option<Object>,
    pub redeemed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Record {
    HostnameLimits(HostnameLimits),
    SharedWebListeners(NodeActor, SharedWebListeners),
    HostnameClaim(Box<HostnameClaim>),
    HostnameOrder(Box<HostnameOrder>),
    HostnameCertificate(HostnameCertificate),
    HostnameCertificateMaterial(Box<HostnameCertificateMaterial>),
    HostnameAcmeAccount(Box<HostnameAcmeAccount>),
    HostnameWrappingKey(HostnameWrappingKeyStatus),
    HostnameOrderTimes(Vec<Timestamp>),
    IngressLimits(IngressLimits),
    IngressBudget(ingress::IngressBudget),
    IngressObservation {
        observation: IngressObservation,
        until: Timestamp,
    },
    IngressReportedStates(Vec<(Version, IngressRuntimeState)>),
    IngressAddresses(Vec<std::net::IpAddr>),
    IngressDelegation(Vec<IngressPortRange>),
    IngressClaim(Box<IngressClaim>),
    IngressRoutes(Vec<Object>),
    IngressFenceEntry {
        listener: IngressRetirement,
        node: NodeActor,
        deadline: Timestamp,
    },
    IngressPermission,
    MeshPlacementAdmission(MeshPlacementAdmission),
    ProjectNetworkSlots(Vec<u8>),
    ProjectNetwork(project_network::ProjectNetwork),
    ProjectNetworkHost(Vec<ProjectScope>),
    PinnedServiceImages(PinnedServiceImages),
    RemoteProgress(RemoteProgress),
    CapacityLedger(CapacityLedger),
    AssignmentNode(Uuid),
    EphemeralObject(Object),
    LeaseCredential(LeaseCredential),
    EphemeralPolicy(EphemeralPolicy),
    PermanentUsage(EphemeralCapacity),
    PermanentObject(Object),
    PermanentReservation(PermanentReservation),
    PermanentPermit(ReportPermit),
    PermanentRuns(Vec<PermanentRun>),
    VolumeCopy(Box<VolumeCopy>),
    VolumeCopyOwner(Object),
    VolumeRecoveryAudit(VolumeRecoveryAudit),
    VolumeEngineFloor(VolumeEngineFloor),
    VolumeBytes(u64),
    VolumeObjects(Vec<Object>),
    PermanentRestart(PermanentRestart),
    ServiceReplicaSpan(u16),
    ServiceHealth(Box<permanent::service::Health>),
    ServiceRestartStreak {
        generation: Version,
        count: u32,
    },
    PermanentWork(PermanentWork),
    PermanentCleanupRun {
        run: PermanentRun,
        revision: Version,
        #[serde(default)]
        reported: bool,
    },
    PermanentProtection(PermanentProtection),
    ExecutionRevision(Version),
    EphemeralUsage(EphemeralUsage),
    EphemeralService(ephemeral::Service),
    EphemeralQueue(ephemeral::Queue),
    EphemeralHold(ephemeral::Hold),
    EphemeralHoldRef(ephemeral::HoldRef),
    EphemeralRank(EphemeralScope),
    EphemeralShapeCount(u32),
    EphemeralShapeId(Uuid),
    EphemeralHistory(std::collections::VecDeque<(Uuid, Object)>),
    EphemeralRefusals {
        minute: u64,
        count: u16,
    },
    EphemeralGeneration(u64),
    JoinBinding(Node),
    Resource(Resource),
    Tombstone,
    Pruned,
    ReceiptQueue(maintenance::ReceiptQueue),
    BudgetReceipt {
        at: Timestamp,
        key: ReceiptKey,
    },
    Maintenance(Maintenance),
    PruneEntry {
        at: Timestamp,
        target: PruneTarget,
    },
    Grant(Object),
    Password(PasswordHash),
    AccessRevision(Cursor),
    Memberships(Vec<Object>),
    Session {
        session: Session,
        revoked: bool,
    },
    Setup(SetupRecord),
    PendingSetup(Verifier),
    Receipt {
        at: Timestamp,
        fingerprint: Fingerprint,
        outcome: Outcome,
    },
    HostContact(HostContact),
    LeaseLedger(Box<LeaseLedger>),
    LeaseExecution(Uuid),
}

/// The caller supplies one transaction/snapshot for the entire call. Results
/// must follow the ordering documented on each method.
pub trait Reader {
    fn get(&self, key: &RecordKey) -> StorageResult<Option<Record>>;

    /// Rows (including tombstones) in `collection`, in ascending UUID byte
    /// order, strictly after `after` if supplied, with at most `limit` rows.
    fn objects(
        &self,
        collection: Collection,
        after: Option<Uuid>,
        limit: usize,
    ) -> StorageResult<Vec<(Object, Record)>>;

    /// First index key after the cursor, without decoding its payload.
    fn next_object_id(
        &self,
        collection: Collection,
        after: Option<Uuid>,
    ) -> StorageResult<Option<Uuid>> {
        Ok(self
            .objects(collection, after, 1)?
            .first()
            .map(|(object, _)| object.id))
    }

    /// Exclusive retention floor and latest committed position. Empty is (0,0).
    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)>;

    /// At most `limit` retained rows strictly after the cursor, ascending.
    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>>;
}

impl<T: Reader + ?Sized> Reader for &T {
    fn get(&self, key: &RecordKey) -> StorageResult<Option<Record>> {
        T::get(self, key)
    }

    fn objects(
        &self,
        collection: Collection,
        after: Option<Uuid>,
        limit: usize,
    ) -> StorageResult<Vec<(Object, Record)>> {
        T::objects(self, collection, after, limit)
    }

    fn next_object_id(
        &self,
        collection: Collection,
        after: Option<Uuid>,
    ) -> StorageResult<Option<Uuid>> {
        T::next_object_id(self, collection, after)
    }

    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)> {
        T::change_bounds(self)
    }

    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>> {
        T::change_rows(self, after, limit)
    }
}

pub trait Transaction: Reader {
    /// Replace a row. Record::Pruned physically removes the exact key.
    /// Record::Tombstone persists a resource ID reservation.
    fn put(&mut self, key: RecordKey, record: Record) -> StorageResult<()>;

    /// Allocate the next position and apply the phase 0 retention bound, in the
    /// same transaction. The first position is 1.
    fn append_change(&mut self, subject: Subject, change: Change) -> StorageResult<()>;
}

#[derive(Clone, Copy)]
enum Failure {
    Rejected(ErrorCode),
    Store(StoreError),
}

impl From<ErrorCode> for Failure {
    fn from(code: ErrorCode) -> Self {
        Self::Rejected(code)
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

type Decision<T> = Result<T, Failure>;

/// Validate before proposal so a pasted Canaveral token never enters the log.
pub fn validate_setup_note(note: &str) -> Result<(), ErrorCode> {
    if mutation::name(note).is_err()
        || [
            CredentialKind::Setup,
            CredentialKind::Join,
            CredentialKind::Session,
            CredentialKind::ProjectKey,
        ]
        .iter()
        .any(|kind| note.contains(kind.prefix()))
    {
        return Err(ErrorCode::InvalidRequest);
    }
    Ok(())
}

fn read_result<T>(result: Decision<T>) -> ReadResult<T> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(Failure::Rejected(code)) => Ok(Err(code)),
        Err(Failure::Store(error)) => Err(error),
    }
}

#[derive(Clone, Copy)]
enum Identity {
    Anonymous,
    Node(NodeActor),
    Join(Verifier),
    Revoked,
    Internal,
    Setup {
        verifier: Verifier,
        usable: bool,
    },
    Person {
        account: Uuid,
        operator: bool,
    },
    Key {
        object: Object,
        read: bool,
        ephemeral_use: bool,
        permanent_write: bool,
    },
}

#[derive(Clone, Copy)]
enum Target {
    Public,
    Installation,
    Organisation(Uuid),
    Project(ProjectScope),
    Object(Object),
}

fn obj(collection: Collection, id: Uuid) -> Object {
    Object { collection, id }
}

impl Collection {
    pub fn organisation(self) -> Option<Uuid> {
        match self {
            Self::Nodes
            | Self::VolumeEngineFloors { .. }
            | Self::PermanentReconcile
            | Self::HostnameReconcile
            | Self::PermanentRuns { .. }
            | Self::Organisations
            | Self::JoinTokens
            | Self::EphemeralWaiting
            | Self::EphemeralHoldDeadline
            | Self::EphemeralTerminal
            | Self::EphemeralRank { .. }
            | Self::EphemeralShapes { .. }
            | Self::EphemeralShapeQueue { .. }
            | Self::EphemeralPriority { .. } => None,
            Self::OrganisationMembers { organisation_id }
            | Self::Projects { organisation_id }
            | Self::SetupCredentials { organisation_id } => Some(organisation_id),
            Self::ProjectMembers { project }
            | Self::ProjectKeys { project }
            | Self::Permanent { project, .. }
            | Self::PermanentLive { project, .. }
            | Self::Volumes { project }
            | Self::LiveVolumes { project }
            | Self::VolumeReferences { project, .. }
            | Self::Ephemeral { project } => Some(project.organisation_id),
        }
    }

    pub fn project(self) -> Option<ProjectScope> {
        match self {
            Self::ProjectMembers { project }
            | Self::ProjectKeys { project }
            | Self::Permanent { project, .. }
            | Self::PermanentLive { project, .. }
            | Self::Volumes { project }
            | Self::LiveVolumes { project }
            | Self::VolumeReferences { project, .. }
            | Self::Ephemeral { project } => Some(project),
            _ => None,
        }
    }

    fn target(self) -> Target {
        if let Some(project) = self.project() {
            Target::Project(project)
        } else if let Some(organisation) = self.organisation() {
            Target::Organisation(organisation)
        } else {
            Target::Installation
        }
    }

    fn read_action(self) -> Action {
        match self {
            Self::Permanent { .. } => return Action::ReadPermanent,
            Self::Volumes { .. } => return Action::ReadVolume,
            Self::LiveVolumes { .. }
            | Self::VolumeReferences { .. }
            | Self::VolumeEngineFloors { .. } => return Action::Internal,
            Self::PermanentLive { .. }
            | Self::PermanentRuns { .. }
            | Self::PermanentReconcile
            | Self::HostnameReconcile => return Action::Internal,
            Self::Ephemeral { .. } => GET_EPHEMERAL,
            Self::EphemeralWaiting
            | Self::EphemeralHoldDeadline
            | Self::EphemeralTerminal
            | Self::EphemeralRank { .. }
            | Self::EphemeralShapes { .. }
            | Self::EphemeralShapeQueue { .. }
            | Self::EphemeralPriority { .. } => return Action::Internal,
            Self::Nodes => GET_NODE,
            Self::JoinTokens => LIST_JOIN_TOKENS,
            Self::Organisations => GET_ORGANISATION,
            Self::OrganisationMembers { .. } => GET_ORGANISATION_MEMBER,
            Self::Projects { .. } => GET_PROJECT,
            Self::ProjectMembers { .. } => GET_PROJECT_MEMBER,
            Self::ProjectKeys { .. } => GET_PROJECT_KEY,
            Self::SetupCredentials { .. } => GET_SETUP_AUDIT,
        }
        .action()
    }

    fn list_action(self) -> Action {
        match self {
            Self::Permanent { .. } => return Action::ReadPermanent,
            Self::Volumes { .. } => return Action::ReadVolume,
            Self::LiveVolumes { .. }
            | Self::VolumeReferences { .. }
            | Self::VolumeEngineFloors { .. } => return Action::Internal,
            Self::PermanentLive { .. }
            | Self::PermanentRuns { .. }
            | Self::PermanentReconcile
            | Self::HostnameReconcile => return Action::Internal,
            Self::Ephemeral { .. } => LIST_EPHEMERAL,
            Self::EphemeralWaiting
            | Self::EphemeralHoldDeadline
            | Self::EphemeralTerminal
            | Self::EphemeralRank { .. }
            | Self::EphemeralShapes { .. }
            | Self::EphemeralShapeQueue { .. }
            | Self::EphemeralPriority { .. } => return Action::Internal,
            Self::Nodes => LIST_NODES,
            Self::JoinTokens => LIST_JOIN_TOKENS,
            Self::Organisations => LIST_ORGANISATIONS,
            Self::OrganisationMembers { .. } => LIST_ORGANISATION_MEMBERS,
            Self::Projects { .. } => LIST_PROJECTS,
            Self::ProjectMembers { .. } => LIST_PROJECT_MEMBERS,
            Self::ProjectKeys { .. } => LIST_PROJECT_KEYS,
            Self::SetupCredentials { .. } => LIST_SETUP_AUDIT,
        }
        .action()
    }
}

impl Target {
    fn scopes(self) -> (Option<Uuid>, Option<ProjectScope>) {
        match self {
            Self::Organisation(org) => (Some(org), None),
            Self::Project(project) => (Some(project.organisation_id), Some(project)),
            Self::Object(object) => match object.collection {
                Collection::Organisations => (Some(object.id), None),
                Collection::Projects { organisation_id } => (
                    Some(organisation_id),
                    Some(ProjectScope {
                        organisation_id,
                        project_id: object.id,
                    }),
                ),
                collection => (collection.organisation(), collection.project()),
            },
            _ => (None, None),
        }
    }
}

fn object_resource(reader: &impl Reader, object: Object) -> StorageResult<Option<Resource>> {
    resource(reader, Subject::Object(object))
}

fn resource(reader: &impl Reader, subject: Subject) -> StorageResult<Option<Resource>> {
    match reader.get(&RecordKey::Subject(subject))? {
        Some(Record::Resource(value)) => Ok(Some(value)),
        None | Some(Record::Tombstone) => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

fn required(reader: &impl Reader, object: Object) -> Decision<Resource> {
    object_resource(reader, object)?.ok_or(ErrorCode::NotFound.into())
}

fn organisation(reader: &impl Reader, id: Uuid) -> StorageResult<Option<Organisation>> {
    match object_resource(reader, obj(Collection::Organisations, id))? {
        Some(Resource::Organisation(value)) => Ok(Some(value)),
        None => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

fn project_object(project: ProjectScope) -> Object {
    obj(
        Collection::Projects {
            organisation_id: project.organisation_id,
        },
        project.project_id,
    )
}

fn grant(reader: &impl Reader, key: RecordKey) -> StorageResult<Option<Resource>> {
    match reader.get(&key)? {
        Some(Record::Grant(object)) => object_resource(reader, object),
        None | Some(Record::Tombstone) => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

fn setup_usable(
    reader: &impl Reader,
    verifier: Verifier,
    setup: &SetupRecord,
    at: Timestamp,
) -> StorageResult<bool> {
    if setup.redeemed || at >= setup.expires_at {
        return Ok(false);
    }
    let Some(member) = setup.member else {
        return Ok(reader.get(&RecordKey::BootstrapSetup)? == Some(Record::PendingSetup(verifier)));
    };
    let Some(Resource::OrganisationMember(value)) = object_resource(reader, member)? else {
        return Ok(false);
    };
    let Some(org) = organisation(reader, value.organisation_id)? else {
        return Ok(false);
    };
    Ok(value.account_id.is_none()
        && org.state == OrganisationState::Active
        && reader.get(&RecordKey::PendingSetup(member))? == Some(Record::PendingSetup(verifier)))
}

fn identify(reader: &impl Reader, actor: Actor, at: Timestamp) -> StorageResult<Identity> {
    Ok(match actor {
        Actor::Anonymous => Identity::Anonymous,
        Actor::Node(node) => Identity::Node(node),
        Actor::Join(verifier) => Identity::Join(verifier),
        Actor::Internal => Identity::Internal,
        Actor::Setup(verifier) => {
            let usable = match reader.get(&RecordKey::Setup(verifier))? {
                Some(Record::Setup(setup)) => setup_usable(reader, verifier, &setup, at)?,
                None => false,
                _ => return Err(StoreError::Corrupt),
            };
            Identity::Setup { verifier, usable }
        }
        Actor::Session(verifier) => match reader.get(&RecordKey::Session(verifier))? {
            Some(Record::Session {
                session,
                revoked: false,
            }) if at < session.expires_at => {
                match resource(reader, Subject::Account(session.account_id))? {
                    Some(Resource::Account(account)) => Identity::Person {
                        account: account.id,
                        operator: account.operator,
                    },
                    _ => return Err(StoreError::Corrupt),
                }
            }
            Some(Record::Session { .. }) | None => Identity::Revoked,
            _ => return Err(StoreError::Corrupt),
        },
        Actor::ProjectKey(verifier) => match reader.get(&RecordKey::ProjectKey(verifier))? {
            Some(Record::Grant(object)) => match object_resource(reader, object)? {
                Some(Resource::ProjectKey(key)) => {
                    let active = organisation(reader, key.project.organisation_id)?
                        .is_some_and(|org| org.state == OrganisationState::Active)
                        && object_resource(reader, project_object(key.project))?.is_some();
                    if !active {
                        Identity::Revoked
                    } else {
                        Identity::Key {
                            object,
                            read: key.actions.contains(&KeyAction::ProjectRead),
                            ephemeral_use: key.actions.contains(&KeyAction::EphemeralUse),
                            permanent_write: key.actions.contains(&KeyAction::PermanentWrite),
                        }
                    }
                }
                None => Identity::Revoked,
                _ => return Err(StoreError::Corrupt),
            },
            Some(Record::Tombstone) | None => Identity::Revoked,
            _ => return Err(StoreError::Corrupt),
        },
    })
}

fn membership_objects(reader: &impl Reader, account: Uuid) -> StorageResult<Vec<Object>> {
    match reader.get(&RecordKey::AccountMemberships(account))? {
        None => Ok(Vec::new()),
        Some(Record::Memberships(objects)) => Ok(objects),
        _ => Err(StoreError::Corrupt),
    }
}

fn account_name(reader: &impl Reader, id: Uuid) -> StorageResult<String> {
    match resource(reader, Subject::Account(id))? {
        Some(Resource::Account(account)) => Ok(account.display_name),
        _ => Err(StoreError::Corrupt),
    }
}

fn project_member_account(
    reader: &impl Reader,
    member: &ProjectMember,
) -> StorageResult<Option<Uuid>> {
    let object = obj(
        Collection::OrganisationMembers {
            organisation_id: member.project.organisation_id,
        },
        member.organisation_member_id,
    );
    match object_resource(reader, object)? {
        Some(Resource::OrganisationMember(member)) => {
            member.account_id.map(Some).ok_or(StoreError::Corrupt)
        }
        None => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

fn project_member_name(reader: &impl Reader, value: &mut Resource) -> Decision<()> {
    match value {
        Resource::OrganisationMember(member) if member.display_name.is_none() => {
            member.display_name = member
                .account_id
                .map(|id| account_name(reader, id))
                .transpose()?;
        }
        Resource::ProjectMember(member) if member.display_name.is_none() => {
            let account = project_member_account(reader, member)?.ok_or(ErrorCode::NotFound)?;
            member.display_name = Some(account_name(reader, account)?);
        }
        _ => {}
    }
    Ok(())
}

fn me(reader: &impl Reader, account_id: Uuid) -> Decision<Me> {
    let Some(Resource::Account(account)) = resource(reader, Subject::Account(account_id))? else {
        return Err(StoreError::Corrupt.into());
    };
    let memberships = membership_objects(reader, account_id)?
        .into_iter()
        .map(|object| match object_resource(reader, object)? {
            Some(Resource::OrganisationMember(mut member))
                if member.account_id == Some(account_id) =>
            {
                member.display_name = Some(account.display_name.clone());
                Ok(member)
            }
            _ => Err(StoreError::Corrupt),
        })
        .collect::<StorageResult<_>>()?;
    Ok(Me {
        account,
        memberships,
    })
}

fn check(reader: &impl Reader, identity: Identity, action: Action, target: Target) -> Decision<()> {
    let (org, project) = target.scopes();
    let mut visible = matches!(target, Target::Public | Target::Installation);
    let principal = match identity {
        Identity::Anonymous | Identity::Join(_) => Principal::Anonymous,
        Identity::Node(_) => Principal::Node,
        Identity::Revoked => Principal::RevokedSession,
        Identity::Internal => Principal::Internal,
        Identity::Setup { usable, .. } => Principal::Setup { usable },
        Identity::Key {
            object,
            read,
            ephemeral_use,
            permanent_write,
        } => {
            let in_project = project.is_some() && project == object.collection.project();
            visible |= in_project
                && read
                && matches!(
                    target,
                    Target::Project(_)
                        | Target::Object(Object {
                            collection: Collection::Projects { .. },
                            ..
                        })
                );
            Principal::ProjectKey {
                in_project,
                project_read: read,
                ephemeral_use,
                permanent_write,
            }
        }
        Identity::Person { account, operator } => {
            let mut organisation_role = None;
            let mut project_role = None;
            visible |= operator
                && matches!(
                    target,
                    Target::Object(Object {
                        collection: Collection::Nodes,
                        ..
                    })
                );
            if let Some(org_id) = org {
                if operator {
                    visible |= matches!(
                        target,
                        Target::Organisation(_)
                            | Target::Object(Object {
                                collection: Collection::Organisations,
                                ..
                            })
                    );
                }
                if organisation(reader, org_id)?
                    .is_some_and(|org| org.state == OrganisationState::Active)
                {
                    if let Some(Resource::OrganisationMember(member)) =
                        grant(reader, RecordKey::OrganisationGrant(org_id, account))?
                    {
                        organisation_role = Some(member.role);
                        if let Some(project) = project {
                            if let Some(Resource::ProjectMember(grant)) =
                                grant(reader, RecordKey::ProjectGrant(project, member.id))?
                            {
                                project_role = Some(grant.role);
                            }
                        }
                        visible |= match target {
                            Target::Organisation(_) => true,
                            Target::Project(_) => {
                                project_role.is_some() || member.role == OrganisationRole::Owner
                            }
                            Target::Object(object) => match object.collection {
                                Collection::Organisations => true,
                                Collection::Projects { .. } => {
                                    project_role.is_some() || member.role == OrganisationRole::Owner
                                }
                                Collection::OrganisationMembers { .. }
                                | Collection::SetupCredentials { .. } => {
                                    member.role == OrganisationRole::Owner
                                }
                                Collection::ProjectMembers { .. }
                                | Collection::ProjectKeys { .. } => {
                                    project_role == Some(ProjectRole::Owner)
                                }
                                Collection::Permanent { .. }
                                | Collection::Volumes { .. }
                                | Collection::Ephemeral { .. } => project_role.is_some(),
                                Collection::LiveVolumes { .. }
                                | Collection::VolumeReferences { .. }
                                | Collection::VolumeEngineFloors { .. }
                                | Collection::PermanentLive { .. }
                                | Collection::PermanentReconcile
                                | Collection::HostnameReconcile
                                | Collection::PermanentRuns { .. } => false,
                                Collection::Nodes
                                | Collection::JoinTokens
                                | Collection::EphemeralWaiting
                                | Collection::EphemeralHoldDeadline
                                | Collection::EphemeralTerminal
                                | Collection::EphemeralRank { .. }
                                | Collection::EphemeralShapes { .. }
                                | Collection::EphemeralShapeQueue { .. }
                                | Collection::EphemeralPriority { .. } => false,
                            },
                            _ => false,
                        };
                    }
                }
            }
            Principal::Session {
                operator,
                organisation: organisation_role,
                project: project_role,
            }
        }
    };
    // Do not distinguish a missing named object from a foreign one on denial.
    if visible && action != Action::ListOrganisations {
        visible = match target {
            Target::Object(object) => object_resource(reader, object)?.is_some(),
            Target::Organisation(id) => organisation(reader, id)?.is_some(),
            Target::Project(project) => object_resource(reader, project_object(project))?.is_some(),
            _ => true,
        };
    }
    authorise(
        principal,
        action,
        if visible {
            Visibility::Visible
        } else {
            Visibility::Hidden
        },
    )?;
    Ok(())
}

/// Panics if the ephemeral, permanent or receipt state breaks one of its
/// invariants. Test and fixture stores run it after every command they apply.
#[cfg(any(test, feature = "testing"))]
pub(crate) fn assert_invariants(tx: &crate::store::MemoryTransaction, after: &dyn std::fmt::Debug) {
    if let Err(problem) = ephemeral::check_invariants(tx) {
        panic!("ephemeral invariant broken after {after:?}: {problem}");
    }
    if let Err(problem) = permanent::check_invariants(tx) {
        panic!("permanent invariant broken after {after:?}: {problem}");
    }
    if let Err(problem) = maintenance::check_receipts(tx) {
        panic!("receipt invariant broken after {after:?}: {problem}");
    }
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn advance_fixture_clock(tx: &mut impl Transaction, at: Timestamp) -> StorageResult<()> {
    let at = at.max(maintenance::clock(tx)?.at);
    maintenance::advance(tx, at)?;
    ephemeral::maintain(tx, at)?;
    ingress::maintain(tx, at)
}

pub fn apply(
    tx: &mut impl Transaction,
    Command::V2(mut command): Command,
) -> StorageResult<Outcome> {
    let at = maintenance::clock(tx)?.at;
    if let Mutation::AdvanceClock {
        expected_at,
        elapsed_seconds,
    } = command.mutation
    {
        let result = if command.actor != Actor::Internal {
            Applied::Rejected(ErrorCode::Forbidden)
        } else if !(1..=CLOCK_TICK_CAP).contains(&elapsed_seconds) {
            Applied::Rejected(ErrorCode::InvalidRequest)
        } else {
            if at == expected_at
                && tx
                    .get(&RecordKey::Subject(Subject::Installation))?
                    .is_some()
            {
                let next = at.saturating_add(u64::from(elapsed_seconds));
                maintenance::advance(tx, next)?;
                ephemeral::maintain(tx, next)?;
                ingress::maintain(tx, next)?;
            }
            Applied::Empty
        };
        return Ok(result.into());
    }
    let initialising = matches!(
        (command.actor, &command.mutation),
        (Actor::Internal, Mutation::Initialise { .. })
    ) && tx
        .get(&RecordKey::Subject(Subject::Installation))?
        .is_none();
    if !initialising {
        command.at = at;
    }
    let decision = apply_command(tx, &command);
    match decision {
        Ok(outcome) => Ok(outcome),
        Err(Failure::Rejected(code)) => Ok(Applied::Rejected(code).into()),
        Err(Failure::Store(error)) => Err(error),
    }
}

/// What a command's operation already settled, before any new work.
enum Settled {
    /// The operation committed before: its recorded outcome.
    Replay(Outcome),
    /// New work, authenticated and authorised, with its receipt key.
    New {
        identity: Identity,
        receipt_key: Option<ReceiptKey>,
        binding_replay: Option<Outcome>,
    },
}

/// Authenticates and authorises a command, then resolves its operation
/// receipt. Apply runs this first; a read runs it alone to replay a committed
/// operation while new work is refused, so both resolve a replay the same way.
fn settle(tx: &impl Reader, command: &CommandV2) -> Decision<Settled> {
    let identity = identify(tx, command.actor, command.at)?;
    let access = mutation_access(&command.mutation)?;
    match command.mutation {
        Mutation::AcceptSetup { verifier } => {
            if !matches!(identity, Identity::Person { .. })
                || !matches!(tx.get(&RecordKey::Setup(verifier))?, Some(Record::Setup(ref setup))
                    if setup.member.is_some() && setup_usable(tx, verifier, setup, command.at)?)
            {
                return Err(ErrorCode::InvalidCredentials.into());
            }
        }
        Mutation::RedeemSetup { .. }
            if !matches!(identity, Identity::Setup { usable: true, .. }) =>
        {
            return Err(ErrorCode::InvalidCredentials.into());
        }
        _ => {}
    }
    hostname::guard(tx, identity, &command.mutation)?;
    ingress::guard(tx, identity, &command.mutation)?;
    ephemeral::guard(tx, identity, &command.mutation)?;
    permanent::guard(tx, identity, &command.mutation)?;
    storage::guard(tx, identity, &command.mutation)?;
    let binding_replay = mutation::cluster_guard(tx, identity, command)?;
    if access.method != Some("INTERNAL")
        && !matches!(
            command.mutation,
            Mutation::ReportInventory { .. }
                | Mutation::ConfirmControlSet { .. }
                | Mutation::ObserveHost { .. }
                | Mutation::IssueIngressProjection { .. }
        )
        && !matches!(
            (&command.mutation, identity),
            (Mutation::RotateNodeIdentity { .. }, Identity::Node(_))
        )
    {
        check(tx, identity, access.action, access.target)?;
    }
    let operation = command.operation.as_ref();
    // Observations can use their execution sequence as their replay watermark.
    let observation = matches!(
        command.mutation,
        Mutation::UpdatePermanentRun {
            update: PermanentRunUpdate::Observe(_),
            ..
        } | Mutation::ReportServiceProbe { .. }
    );
    if access.method.is_some() && operation.is_none() && !observation {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let receipt_key = match (access.method, identity, operation) {
        (Some(method), Identity::Person { account, .. }, Some(operation)) => Some(ReceiptKey {
            principal: if let (Mutation::SignOut, Actor::Session(verifier)) =
                (&command.mutation, command.actor)
            {
                ReceiptPrincipal::Session(verifier)
            } else {
                ReceiptPrincipal::Account(account)
            },
            method: method.to_owned(),
            path: access.path,
            operation_id: operation.id,
        }),
        (Some(method), Identity::Setup { verifier, .. }, Some(operation)) => Some(ReceiptKey {
            principal: ReceiptPrincipal::Setup(verifier),
            method: method.to_owned(),
            path: access.path,
            operation_id: operation.id,
        }),
        (Some(method), identity @ (Identity::Node(_) | Identity::Join(_)), Some(operation)) => {
            Some(ReceiptKey {
                principal: match identity {
                    Identity::Node(node) => ReceiptPrincipal::Node(node),
                    Identity::Join(verifier) => ReceiptPrincipal::Join(verifier),
                    _ => return Err(ErrorCode::Unauthenticated.into()),
                },
                method: method.to_owned(),
                path: access.path,
                operation_id: operation.id,
            })
        }
        (Some(method), Identity::Key { .. }, Some(operation)) => {
            let Actor::ProjectKey(verifier) = command.actor else {
                return Err(StoreError::Corrupt.into());
            };
            Some(ReceiptKey {
                principal: ReceiptPrincipal::ProjectKey(verifier),
                method: method.to_owned(),
                path: access.path,
                operation_id: operation.id,
            })
        }
        (Some("INTERNAL"), Identity::Internal, Some(operation)) => Some(ReceiptKey {
            principal: ReceiptPrincipal::Internal,
            method: "INTERNAL".to_owned(),
            path: access.path,
            operation_id: operation.id,
        }),
        _ => None,
    };
    if let Some(key) = &receipt_key {
        if let Some(record) = tx.get(&RecordKey::Receipt(key.clone()))? {
            let Record::Receipt {
                fingerprint,
                outcome,
                ..
            } = record
            else {
                return Err(StoreError::Corrupt.into());
            };
            if Some(fingerprint) == operation.map(|op| op.fingerprint) {
                // A raw lease key cannot be returned twice, so a claim replays
                // against the key it issued instead of its recorded outcome.
                if let (
                    Mutation::IssueLeaseKey {
                        scope,
                        generation,
                        previous,
                        ..
                    },
                    Outcome::V1(Applied::Empty),
                ) = (&command.mutation, &outcome)
                {
                    return lease_key::replay(
                        tx,
                        identity,
                        command.at,
                        *scope,
                        *generation,
                        *previous,
                    )
                    .map(Settled::Replay);
                }
                // A replay returns the recorded outcome unchanged, whatever
                // has happened to the resource since.
                return Ok(Settled::Replay(outcome));
            }
            return Err(ErrorCode::OperationConflict.into());
        }
        if matches!(&binding_replay, Some(Outcome::V1(Applied::Resource(Resource::Node(node))))
            if node.cluster.state == NodeState::Active)
        {
            return Ok(Settled::Replay(
                binding_replay.expect("active enrolment replay"),
            ));
        }
    }
    Ok(Settled::New {
        identity,
        receipt_key,
        binding_replay,
    })
}

/// The committed outcome of `command`'s operation, if it has one. The daemon
/// asks before refusing new work, so a retry of a committed operation still
/// gets its outcome while the work itself would be refused.
fn replay(reader: &impl Reader, command: &CommandV2) -> Decision<Option<Outcome>> {
    Ok(match settle(reader, command)? {
        Settled::Replay(outcome) => Some(outcome),
        Settled::New { .. } => None,
    })
}

fn apply_command(tx: &mut impl Transaction, command: &CommandV2) -> Decision<Outcome> {
    let (identity, receipt_key, binding_replay) = match settle(tx, command)? {
        Settled::Replay(outcome) => return Ok(outcome),
        Settled::New {
            identity,
            receipt_key,
            binding_replay,
        } => (identity, receipt_key, binding_replay),
    };
    let operation = command.operation.as_ref();
    // Receipt accounting follows the command's budget; the receipt key, and
    // so the operation's identity, never includes it.
    let budget = match &receipt_key {
        Some(key) => Some(receipt_budget(tx, key.principal, &command.mutation)?),
        None => None,
    };
    let terminal = terminal(tx, &command.mutation)?;
    // Admission depends only on this budget's own receipts. Terminal budgets
    // have no quota, so cleanup is admitted whatever other traffic has spent.
    if let Some(budget) = budget {
        if !maintenance::admit(tx, budget, command.at)? {
            return Err(ErrorCode::ReceiptQuotaExceeded.into());
        }
    }
    // A lifecycle command's live lookup runs only after its receipt is
    // checked, so a retried command returns its recorded outcome even once
    // the request it named has been forgotten.
    ephemeral::bind(tx, identity, &command.mutation)?;
    let (normalised, expiry) = relative_time(tx, command)?;
    let command = normalised.as_ref().unwrap_or(command);
    let plan = match binding_replay {
        Some(Outcome::V1(applied)) => Plan::new(applied),
        None => match prepare(tx, identity, command) {
            Ok(plan) => plan,
            // A stale claim must leave its operation ID available for re-proposal.
            Err(
                error @ Failure::Rejected(
                    ErrorCode::RateLimited
                    | ErrorCode::LeaseKeyClaimRaced
                    | ErrorCode::HostnameVerificationLimited,
                ),
            ) => return Err(error),
            Err(Failure::Rejected(code)) => Plan::new(Applied::Rejected(code)),
            Err(error) => return Err(error),
        },
    };
    let changed = !plan.writes.is_empty() || !plan.events.is_empty();
    let mut applied = plan.outcome;
    // A terminal command records its fact once. A redundant one (the fact is
    // already recorded) or a refused one is answered from the current state
    // and leaves no receipt, so repeating it cannot grow storage.
    let receipted = !terminal || (changed && !matches!(applied, Applied::Rejected(_)));
    if terminal {
        applied = compact(applied);
    }
    if !plan.events.is_empty() {
        let (_, Cursor(latest)) = tx.change_bounds()?;
        latest
            .checked_add(plan.events.len() as u64)
            .ok_or(StoreError::Corrupt)?;
    }
    let mut prune_targets = Vec::new();
    for (key, row) in plan.writes {
        match (&key, &row) {
            (RecordKey::HostnameEpoch(hostname), Record::ExecutionRevision(generation)) => {
                prune_targets.push(PruneTarget::HostnameEpoch {
                    hostname: hostname.clone(),
                    generation: *generation,
                });
            }
            (
                RecordKey::Setup(verifier),
                Record::Setup(SetupRecord {
                    redeemed: false, ..
                }),
            ) => {
                prune_targets.push(PruneTarget::Setup {
                    verifier: *verifier,
                });
            }
            (
                RecordKey::Session(verifier),
                Record::Session {
                    session,
                    revoked: false,
                },
            ) => {
                prune_targets.push(PruneTarget::Session {
                    verifier: *verifier,
                    account_id: session.account_id,
                    session_id: session.id,
                });
            }
            _ => {}
        }
        tx.put(key, row)?;
    }
    // Capture names after the command's writes, including a new or renamed account.
    // Only the outcome and change log carry the projection.
    if let Applied::Resource(value) = &mut applied {
        project_member_name(tx, value).map_err(projection_failure)?;
    }
    if let Some(expires_at) = expiry {
        if !matches!(applied, Applied::Rejected(_)) {
            applied = Applied::Timed {
                outcome: Box::new(applied),
                expires_at,
            };
        }
    }
    let outcome = applied.into();
    for (subject, mut change) in plan.events {
        ephemeral::record_terminal(tx, subject, &change, command.at)?;
        if let Change::Upsert { resource } = &mut change {
            project_member_name(tx, resource).map_err(projection_failure)?;
        }
        tx.append_change(subject, change)?;
    }
    if let (Some(key), Some(operation), Some(budget), true) =
        (receipt_key, operation, budget, receipted)
    {
        tx.put(
            RecordKey::Receipt(key.clone()),
            Record::Receipt {
                at: command.at,
                fingerprint: operation.fingerprint,
                outcome: Outcome::clone(&outcome),
            },
        )?;
        prune_targets.extend(maintenance::record(tx, key, budget, command.at)?);
    }
    maintenance::schedule(tx, prune_targets, command.at)?;
    Ok(outcome)
}

fn relative_time(
    reader: &impl Reader,
    command: &CommandV2,
) -> Decision<(Option<CommandV2>, Option<Timestamp>)> {
    let Mutation::RelativeTime { seconds, mutation } = &command.mutation else {
        return Ok((None, None));
    };
    let mut normalised = command.clone();
    normalised.mutation = *mutation.clone();
    let at = command.at;
    let at_plus = |at: Timestamp, seconds: Option<u32>, default: u64| -> Decision<Timestamp> {
        let duration = seconds.map_or(default, u64::from);
        if duration == 0 {
            return Err(ErrorCode::InvalidRequest.into());
        }
        Ok(issuer_deadline(at, duration).ok_or(ErrorCode::InvalidRequest)?)
    };
    let expiry = match &mut normalised.mutation {
        Mutation::CreateOrganisation {
            setup: Some(grant), ..
        }
        | Mutation::CreateOrganisationMember { setup: grant, .. }
        | Mutation::IssueSetup { setup: grant, .. }
        | Mutation::IssueFirstOwnerSetup { setup: grant, .. } => {
            grant.expires_at = at_plus(at, *seconds, MAX_SETUP_LIFETIME)?;
            grant.expires_at
        }
        Mutation::SignIn { expires_at, .. } if command.actor == Actor::Internal => {
            *expires_at = at_plus(at, *seconds, MAX_SESSION_LIFETIME)?;
            *expires_at
        }
        Mutation::SubmitEphemeral {
            project,
            request_id,
            spec,
        } => {
            spec.queue_deadline =
                ephemeral::relative_queue_deadline(reader, *project, *request_id, at, *seconds)?;
            spec.queue_deadline
        }
        Mutation::RenewEphemeral { deadline, .. } => {
            *deadline = at_plus(at, *seconds, 0)?;
            *deadline
        }
        _ => return Err(ErrorCode::InvalidRequest.into()),
    };
    Ok((Some(normalised), Some(expiry)))
}

fn projection_failure(error: Failure) -> StoreError {
    match error {
        Failure::Store(error) => error,
        Failure::Rejected(_) => StoreError::Corrupt,
    }
}

pub fn read_view(reader: &impl Reader, query: Query) -> ReadResult<Versioned<View>> {
    read_result(read_snapshot(reader, query))
}

fn cluster_nodes(reader: &impl Reader) -> Decision<(Uuid, Vec<Node>)> {
    let Some(Resource::Installation(installation)) = resource(reader, Subject::Installation)?
    else {
        return Err(ErrorCode::NotFound.into());
    };
    let mut nodes = Vec::new();
    let mut after = None;
    loop {
        let rows = reader.objects(Collection::Nodes, after, MAX_PAGE_SIZE.into())?;
        let done = rows.len() < MAX_PAGE_SIZE.into();
        for (object, record) in rows {
            after = Some(object.id);
            if let Record::Resource(Resource::Node(node)) = record {
                nodes.push(node);
            }
        }
        if done {
            break;
        }
    }
    Ok((installation.id, nodes))
}

fn read_snapshot(reader: &impl Reader, query: Query) -> Decision<Versioned<View>> {
    let at = maintenance::clock(reader)?.at;
    let identity = identify(reader, query.actor, at)?;
    let value = match query.kind {
        QueryKind::Hostname(query) => hostname::read(reader, identity, query)?,
        QueryKind::Ingress(query) => ingress::read(reader, identity, query)?,
        QueryKind::Get(Subject::Installation) => {
            check(
                reader,
                identity,
                GET_INSTALLATION.action(),
                Target::Installation,
            )?;
            View::Resource(resource(reader, Subject::Installation)?.ok_or(ErrorCode::NotFound)?)
        }
        QueryKind::Get(Subject::Object(object)) => {
            check(
                reader,
                identity,
                object.collection.read_action(),
                Target::Object(object),
            )?;
            let mut value = required(reader, object)?;
            project_member_name(reader, &mut value).map_err(projection_failure)?;
            if let Resource::Permanent(permanent) = &mut value {
                remote_service::project_status(reader, object, permanent)
                    .map_err(projection_failure)?;
                ingress::project_status(reader, object, permanent).map_err(projection_failure)?;
            }
            View::Resource(value)
        }
        QueryKind::Get(Subject::Account(_)) => return Err(ErrorCode::NotFound.into()),
        QueryKind::List {
            collection,
            after,
            limit,
        } => View::Page(list(reader, identity, collection, after, limit, at)?),
        QueryKind::GrantCandidates {
            project,
            after,
            limit,
        } => View::GrantCandidates(grant_candidates(reader, identity, project, after, limit)?),
        QueryKind::LocalNode { node_id } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            View::Resource(required(reader, obj(Collection::Nodes, node_id))?)
        }
        QueryKind::HostContact { node } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            View::HostContact(crate::host_contact::read(reader, node)?)
        }
        QueryKind::LeaseAdmission {
            execution_generation,
        } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            View::LeaseAdmission(lease_admission(reader, execution_generation)?)
        }
        QueryKind::ContainerFenceFloor {
            node,
            ref executions,
        } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            if executions.len() > 1024 {
                return Err(ErrorCode::InvalidRequest.into());
            }
            View::ContainerFenceFloor(crate::lease::container_fence_floor(
                reader, node, executions,
            )?)
        }
        QueryKind::ExplainPlacement(request) => {
            check(
                reader,
                identity,
                EXPLAIN_PLACEMENT.action(),
                Target::Installation,
            )?;
            request.validate()?;
            View::Placement(placement_explanation(reader, &request, at, None)?)
        }
        QueryKind::ServicePlacement {
            object,
            replica,
            time,
        } => remote_service::placement(reader, identity, object, replica, time)?,
        QueryKind::RemoteDispatch {
            after,
            ref enrolment_key,
            controller,
            time,
        } => remote_service::dispatch(reader, identity, after, enrolment_key, controller, time)?,
        QueryKind::PlanPlacement {
            workload_id,
            request,
        } => {
            scheduler_control(reader, identity)?;
            request.validate()?;
            let decision = match reader.get(&RecordKey::AssignmentNode(workload_id))? {
                Some(Record::AssignmentNode(_)) => {
                    PlacementDecision::blocked(ErrorCode::AssignmentAlreadyReserved)
                }
                None => placement_explanation(reader, &request, at, Some(workload_id))?.decision,
                _ => return Err(StoreError::Corrupt.into()),
            };
            View::PlacementDecision(decision)
        }
        QueryKind::AssignmentNode { workload_id } => {
            scheduler_control(reader, identity)?;
            let target = match reader.get(&RecordKey::AssignmentNode(workload_id))? {
                Some(Record::AssignmentNode(node_id)) => {
                    let Resource::Node(node) = required(reader, obj(Collection::Nodes, node_id))?
                    else {
                        return Err(StoreError::Corrupt.into());
                    };
                    Some(NodeActor {
                        node_id,
                        incarnation: node.cluster.incarnation,
                    })
                }
                None => None,
                _ => return Err(StoreError::Corrupt.into()),
            };
            View::AssignmentNode(target)
        }
        QueryKind::PermanentReconcile { after, limit } => {
            scheduler_control(reader, identity)?;
            let limit = page_size(limit)?;
            let rows = reader.objects(Collection::PermanentReconcile, after, limit)?;
            let mut items = Vec::with_capacity(rows.len());
            let mut next_after = None;
            for (index, record) in rows {
                let Record::PermanentObject(object) = record else {
                    return Err(StoreError::Corrupt.into());
                };
                let value = permanent::row(reader, object)?;
                items.push(PermanentReconcileItem {
                    object,
                    replicas: value.spec.replica_count(),
                    retiring: permanent::retiring_replica(reader, object, &value)?,
                });
                next_after = Some(index.id);
            }
            View::PermanentReconcile { items, next_after }
        }
        QueryKind::PermanentRunScan { after } => {
            let Identity::Node(node) = identity else {
                return Err(ErrorCode::Unauthenticated.into());
            };
            mutation::current_node(reader, node)?;
            let entry = reader
                .objects(Collection::PermanentRuns { node }, after, 1)?
                .pop();
            match entry {
                Some((index, record)) => {
                    let work = match record {
                        Record::PermanentWork(work) => work,
                        Record::PermanentCleanupRun { run, .. } => run.work,
                        _ => return Err(StoreError::Corrupt.into()),
                    };
                    View::PermanentRunScan {
                        work: Some(work),
                        next_after: Some(index.id),
                    }
                }
                None => View::PermanentRunScan {
                    work: None,
                    next_after: None,
                },
            }
        }
        QueryKind::PermanentCleanupRun { work } => {
            permanent::cleanup_run_view(reader, identity, work)?
        }
        QueryKind::PermanentScanAfter { after, runs } => {
            let collection = if runs {
                let Identity::Node(node) = identity else {
                    return Err(ErrorCode::Unauthenticated.into());
                };
                mutation::current_node(reader, node)?;
                Collection::PermanentRuns { node }
            } else {
                scheduler_control(reader, identity)?;
                Collection::PermanentReconcile
            };
            View::PermanentScanAfter(reader.next_object_id(collection, after)?)
        }
        QueryKind::ProjectEndpoints { consumer } => {
            project_endpoints::read(reader, identity, consumer)?
        }
        QueryKind::ServiceEndpoints {
            object,
            consumer,
            after,
            limit,
        } => permanent::service::endpoints(reader, identity, object, consumer, after, limit)?,
        QueryKind::PermanentExecution { object, replica } => View::PermanentExecution(Box::new(
            permanent::execution(reader, identity, object, replica)?,
        )),
        QueryKind::LocalCluster => {
            check(reader, identity, Action::Internal, Target::Public)?;
            let (installation_id, nodes) = cluster_nodes(reader)?;
            View::LocalCluster {
                installation_id,
                nodes,
            }
        }
        QueryKind::JoinMaterial => {
            check(
                reader,
                identity,
                GET_JOIN_MATERIAL.action(),
                Target::Installation,
            )?;
            let (installation_id, nodes) = cluster_nodes(reader)?;
            View::JoinMaterial(JoinMaterial::from_nodes(installation_id, &nodes))
        }
        QueryKind::NodeUsage { node_id } => {
            let object = obj(Collection::Nodes, node_id);
            check(
                reader,
                identity,
                GET_NODE_USAGE.action(),
                Target::Object(object),
            )?;
            let Resource::Node(node) = required(reader, object)? else {
                return Err(StoreError::Corrupt.into());
            };
            View::NodeUsage(
                mutation::node_ledger(reader, node_id)?.usage_summary(node.cluster.budgets),
            )
        }
        QueryKind::Clock => {
            if !matches!(identity, Identity::Internal) {
                return Err(ErrorCode::Forbidden.into());
            }
            View::Clock(at)
        }
        QueryKind::EphemeralCeiling { organisation_id } => {
            check(
                reader,
                identity,
                GET_ORG_EPHEMERAL_CEILING.action(),
                Target::Organisation(organisation_id),
            )?;
            View::EphemeralPolicy(ephemeral::ceiling(reader, organisation_id)?)
        }
        QueryKind::LeaseKeyPrevious { scope } => {
            View::LeaseKeyPrevious(lease_key::previous(reader, identity, scope)?)
        }
        QueryKind::BulkLease {
            control,
            target,
            verifier,
        } => {
            if !matches!(identity, Identity::Internal) {
                return Err(ErrorCode::NotFound.into());
            }
            View::BulkLease(lease_key::check_bulk(
                reader, at, control, target, verifier,
            )?)
        }
        QueryKind::LeaseTarget { scope, verifier }
        | QueryKind::LifecycleLeaseTarget { scope, verifier } => {
            if !matches!(identity, Identity::Internal) {
                return Err(ErrorCode::NotFound.into());
            }
            let lifecycle = matches!(query.kind, QueryKind::LifecycleLeaseTarget { .. });
            View::LeaseTarget(lease_key::check_key(
                reader, at, scope, verifier, lifecycle,
            )?)
        }
        QueryKind::EphemeralPolicy(scope) => ephemeral::read_policy(reader, identity, scope)?,
        QueryKind::EphemeralQueue => {
            check(
                reader,
                identity,
                GET_EPHEMERAL_QUEUE.action(),
                Target::Installation,
            )?;
            View::EphemeralQueue(EphemeralQueueSummary {
                waiting: ephemeral::queue(reader)?.waiting,
            })
        }
        QueryKind::ExplainEphemeral {
            project,
            request_id,
        } => ephemeral::explain(reader, identity, at, project, request_id)?,
        QueryKind::PlanEphemeralAdmission => {
            scheduler_control(reader, identity)?;
            View::EphemeralAdmission(ephemeral::choose(reader, at)?)
        }
        QueryKind::NodeDefaults => {
            check(
                reader,
                identity,
                GET_NODE_DEFAULTS.action(),
                Target::Installation,
            )?;
            View::Resource(Resource::NodeDefaults(mutation::node_defaults(reader)?))
        }
        QueryKind::CapacityLedger { node } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            mutation::current_node(reader, node)?;
            View::CapacityLedger(mutation::node_ledger(reader, node.node_id)?)
        }
        QueryKind::LocalInstallationStatus { setup } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            let Some(Resource::Installation(installation)) =
                resource(reader, Subject::Installation)?
            else {
                return Err(ErrorCode::NotFound.into());
            };
            let setup_active = if let Some(verifier) = setup {
                match reader.get(&RecordKey::Setup(verifier))? {
                    Some(Record::Setup(setup)) if setup.member.is_none() => {
                        setup_usable(reader, verifier, &setup, at)?
                    }
                    _ => false,
                }
            } else {
                false
            };
            View::LocalInstallationStatus {
                name: installation.name,
                setup_active,
            }
        }
        QueryKind::PlanVolume { object } => storage::plan_volume(reader, identity, object)?,
        QueryKind::VolumeRecovery { object } => storage::recovery(reader, identity, object)?,
        QueryKind::VolumeCopy { object } => storage::copy_view(reader, identity, object)?,
        QueryKind::VolumeEngineFloor { volume_id } => {
            storage::engine_floor(reader, identity, volume_id)?
        }
        QueryKind::VolumeEngineFloors { after, limit } => {
            storage::engine_floors(reader, identity, after, limit)?
        }
        QueryKind::Me => {
            check(reader, identity, GET_ME.action(), Target::Public)?;
            let Identity::Person { account, .. } = identity else {
                return Err(StoreError::Corrupt.into());
            };
            View::Me(me(reader, account)?)
        }
        QueryKind::CheckSetup => match identity {
            Identity::Setup { usable: true, .. } => View::SetupUsable,
            _ => return Err(ErrorCode::InvalidCredentials.into()),
        },
        QueryKind::Login { account_id } => {
            check(reader, identity, Action::Internal, Target::Public)?;
            match (
                resource(reader, Subject::Account(account_id))?,
                reader.get(&RecordKey::Password(account_id))?,
            ) {
                (Some(Resource::Account(account)), Some(Record::Password(password))) => {
                    View::Login {
                        account_id,
                        version: account.version,
                        password,
                    }
                }
                (None, None) => return Err(ErrorCode::InvalidCredentials.into()),
                _ => return Err(StoreError::Corrupt.into()),
            }
        }
        QueryKind::Session => {
            check(reader, identity, GET_ME.action(), Target::Public)?;
            let Actor::Session(verifier) = query.actor else {
                return Err(StoreError::Corrupt.into());
            };
            let Some(Record::Session { session, .. }) =
                reader.get(&RecordKey::Session(verifier))?
            else {
                return Err(StoreError::Corrupt.into());
            };
            View::Session(session)
        }
        QueryKind::WatchCheckpoint(scope) => {
            View::WatchCheckpoint(check_watch(reader, identity, scope)?)
        }
        QueryKind::Replay(command) => {
            // The query's actor must be the command's: a caller can replay
            // only its own operations. Apply judges a command at the
            // committed clock, and so does this lookup.
            if command.actor != query.actor {
                return Err(ErrorCode::Forbidden.into());
            }
            let mut command = *command;
            command.at = at;
            View::Replay(replay(reader, &command)?)
        }
    };
    Ok(Versioned {
        cursor: reader.change_bounds()?.1,
        value,
    })
}

fn page_size(limit: u16) -> Decision<usize> {
    if (1..=MAX_PAGE_SIZE).contains(&limit) {
        Ok(usize::from(limit))
    } else {
        Err(ErrorCode::InvalidRequest.into())
    }
}

fn scheduler_control(reader: &impl Reader, identity: Identity) -> Decision<()> {
    let Identity::Node(actor) = identity else {
        return Err(ErrorCode::Unauthenticated.into());
    };
    let source = mutation::current_node(reader, actor)?;
    if source.cluster.state != NodeState::Active || !source.cluster.roles.control {
        return Err(ErrorCode::Forbidden.into());
    }
    Ok(())
}

fn placement_explanation(
    reader: &impl Reader,
    request: &PlacementRequest,
    at: Timestamp,
    workload: Option<Uuid>,
) -> Decision<PlacementExplanation> {
    let mut nodes = Vec::new();
    let mut after = None;
    loop {
        let page = reader.objects(Collection::Nodes, after, 128)?;
        if page.is_empty() {
            break;
        }
        for (object, record) in page {
            after = Some(object.id);
            let Record::Resource(Resource::Node(node)) = record else {
                if record == Record::Tombstone {
                    continue;
                }
                return Err(StoreError::Corrupt.into());
            };
            if let Some(workload) = workload {
                if !ephemeral::placement_allowed(reader, node.id, at, workload, request)? {
                    continue;
                }
            }
            let ledger = mutation::node_ledger(reader, node.id)?;
            nodes.push(scheduler::explain_node(
                request,
                PlacementNode {
                    node: &node,
                    ledger: &ledger,
                },
            ));
        }
    }
    Ok(PlacementExplanation {
        decision: scheduler::summarize(nodes.iter().copied()),
        nodes,
    })
}

fn list(
    reader: &impl Reader,
    identity: Identity,
    collection: Collection,
    after: Option<Uuid>,
    limit: u16,
    at: Timestamp,
) -> Decision<Page> {
    let limit = page_size(limit)?;
    check(
        reader,
        identity,
        collection.list_action(),
        collection.target(),
    )?;
    if let Some(project) = collection.project() {
        required(reader, project_object(project))?;
    } else if let Some(org) = collection.organisation() {
        required(reader, obj(Collection::Organisations, org))?;
    }

    let watch = match collection {
        Collection::Nodes => Some(WatchScope::Installation),
        Collection::JoinTokens
        | Collection::EphemeralWaiting
        | Collection::EphemeralHoldDeadline
        | Collection::EphemeralTerminal
        | Collection::Ephemeral { .. }
        | Collection::EphemeralRank { .. }
        | Collection::EphemeralShapes { .. }
        | Collection::EphemeralShapeQueue { .. }
        | Collection::EphemeralPriority { .. } => None,
        Collection::Organisations
            if matches!(identity, Identity::Person { operator: true, .. }) =>
        {
            Some(WatchScope::Installation)
        }
        Collection::Organisations => None,
        Collection::OrganisationMembers { organisation_id }
        | Collection::Projects { organisation_id }
        | Collection::SetupCredentials { organisation_id } => {
            Some(WatchScope::Organisation { organisation_id })
        }
        Collection::LiveVolumes { .. }
        | Collection::VolumeReferences { .. }
        | Collection::PermanentLive { .. }
        | Collection::VolumeEngineFloors { .. }
        | Collection::PermanentReconcile
        | Collection::HostnameReconcile
        | Collection::PermanentRuns { .. } => None,
        Collection::Volumes { project }
        | Collection::Permanent { project, .. }
        | Collection::ProjectMembers { project }
        | Collection::ProjectKeys { project } => Some(WatchScope::Project { project }),
    }
    .map(|scope| check_watch(reader, identity, scope).map(|grant| (scope, grant)))
    .transpose()?;
    let mut items = Vec::new();
    let mut last = None;
    let scan_collection = match collection {
        Collection::Volumes { project } => Collection::LiveVolumes { project },
        Collection::Permanent {
            project,
            resource_kind: kind,
        } => Collection::PermanentLive {
            project,
            resource_kind: kind,
        },
        _ => collection,
    };
    let mut scan_after = after;
    loop {
        let rows = reader.objects(scan_collection, scan_after, MAX_PAGE_SIZE.into())?;
        let done = rows.len() < MAX_PAGE_SIZE.into();
        for (object, row) in rows {
            scan_after = Some(object.id);
            let Record::Resource(mut value) = row else {
                continue;
            };
            if matches!(
                collection,
                Collection::Organisations | Collection::Projects { .. }
            ) {
                match check(
                    reader,
                    identity,
                    collection.read_action(),
                    Target::Object(object),
                ) {
                    Ok(()) => {}
                    Err(Failure::Rejected(_)) => continue,
                    Err(error) => return Err(error),
                }
            }
            if items.len() == limit {
                return Ok(Page {
                    items,
                    next_after: last,
                    watch,
                });
            }
            last = Some(object.id);
            project_member_name(reader, &mut value).map_err(projection_failure)?;
            if let Resource::Permanent(permanent) = &mut value {
                permanent::strip_retired_conditions(permanent);
            }
            if let Resource::JoinToken(token) = &mut value {
                if token.state == JoinTokenState::Available && at >= token.expires_at {
                    token.state = JoinTokenState::Expired;
                }
            }
            items.push(value);
        }
        if done {
            return Ok(Page {
                items,
                next_after: None,
                watch,
            });
        }
    }
}

fn grant_candidates(
    reader: &impl Reader,
    identity: Identity,
    project: ProjectScope,
    mut after: Option<Uuid>,
    limit: u16,
) -> Decision<GrantCandidatePage> {
    check(
        reader,
        identity,
        LIST_GRANT_CANDIDATES.action(),
        Target::Project(project),
    )?;
    required(reader, project_object(project))?;
    let limit = page_size(limit)?;
    let collection = Collection::OrganisationMembers {
        organisation_id: project.organisation_id,
    };
    let mut items: Vec<GrantCandidate> = Vec::new();
    loop {
        let rows = reader.objects(collection, after, MAX_PAGE_SIZE.into())?;
        let done = rows.len() < MAX_PAGE_SIZE.into();
        for (object, row) in rows {
            after = Some(object.id);
            let Record::Resource(Resource::OrganisationMember(OrganisationMember {
                account_id: Some(account_id),
                ..
            })) = row
            else {
                continue;
            };
            if items.len() == limit {
                return Ok(GrantCandidatePage {
                    next_after: items.last().map(|item| item.membership_id),
                    items,
                });
            }
            items.push(GrantCandidate {
                membership_id: object.id,
                display_name: account_name(reader, account_id)?,
            });
        }
        if done {
            return Ok(GrantCandidatePage {
                next_after: None,
                items,
            });
        }
    }
}

fn check_watch(
    reader: &impl Reader,
    identity: Identity,
    scope: WatchScope,
) -> Decision<WatchGrant> {
    let (action, target) = match scope {
        WatchScope::Installation => (WATCH_RESOURCES.actions[0], Target::Installation),
        WatchScope::Organisation { organisation_id } => (
            WATCH_RESOURCES.actions[1],
            Target::Organisation(organisation_id),
        ),
        WatchScope::Project { project } => (WATCH_RESOURCES.actions[2], Target::Project(project)),
    };
    check(reader, identity, action, target)?;
    if let WatchScope::Project { project } = scope {
        required(reader, project_object(project))?;
    }
    let (membership_revision, scope_revision) = match (identity, scope) {
        (Identity::Person { account, .. }, WatchScope::Organisation { organisation_id }) => (
            access_revision(
                reader,
                RecordKey::MembershipRevision(organisation_id, account),
            )?,
            access_revision(
                reader,
                RecordKey::OrganisationWatchRevision(organisation_id, account),
            )?,
        ),
        (Identity::Person { account, .. }, WatchScope::Project { project }) => (
            access_revision(
                reader,
                RecordKey::MembershipRevision(project.organisation_id, account),
            )?,
            access_revision(reader, RecordKey::ProjectWatchRevision(account, project))?,
        ),
        _ => (Cursor::default(), Cursor::default()),
    };
    let organisation_revision = match target.scopes().0 {
        Some(id) => access_revision(reader, RecordKey::OrganisationRevision(id))?,
        None => Cursor::default(),
    };
    Ok(WatchGrant {
        membership_revision,
        scope_revision,
        organisation_revision,
    })
}

fn access_revision(reader: &impl Reader, key: RecordKey) -> StorageResult<Cursor> {
    match reader.get(&key)? {
        None => Ok(Cursor::default()),
        Some(Record::AccessRevision(revision)) => Ok(revision),
        _ => Err(StoreError::Corrupt),
    }
}

pub fn scan_changes(reader: &impl Reader, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
    read_result(change_snapshot(reader, scope, cursor))
}

fn change_snapshot(reader: &impl Reader, scope: Scope, mut cursor: Cursor) -> Decision<Batch> {
    let identity = identify(reader, scope.actor, maintenance::clock(reader)?.at)?;
    if check_watch(reader, identity, scope.watch)? != scope.grant {
        return Err(ErrorCode::Forbidden.into());
    }
    let limit = page_size(scope.limit)?;
    let (floor, high_water) = reader.change_bounds()?;
    if cursor < floor
        || cursor < scope.grant.membership_revision
        || cursor < scope.grant.scope_revision
        || cursor < scope.grant.organisation_revision
        || cursor > high_water
    {
        return Err(ErrorCode::CursorExpired.into());
    }
    let mut records = Vec::new();
    while cursor < high_water {
        let rows = reader.change_rows(cursor, MAX_PAGE_SIZE.into())?;
        if rows.is_empty() {
            return Err(StoreError::Corrupt.into());
        }
        for mut record in rows {
            if matches!(record.change, Change::OwnerSetupCompleted { .. })
                && scope.watch != WatchScope::Installation
            {
                cursor = record.cursor;
                continue;
            }
            if let Some((action, target)) = watch_target(scope.watch, record.subject) {
                match check(reader, identity, action, target) {
                    Ok(()) if records.len() == limit => {
                        return Ok(Batch {
                            records,
                            cursor,
                            more: true,
                        })
                    }
                    Ok(()) => {
                        if let Change::OwnerSetupCompleted { organisation } = record.change {
                            record.change = Change::Upsert {
                                resource: Resource::Organisation(organisation),
                            };
                        }
                        if let Change::Upsert { resource } = &mut record.change {
                            project_member_name(reader, resource).map_err(projection_failure)?;
                        }
                        cursor = record.cursor;
                        records.push(record);
                        continue;
                    }
                    Err(Failure::Rejected(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            cursor = record.cursor;
        }
    }
    Ok(Batch {
        records,
        cursor,
        more: false,
    })
}

fn watch_target(watch: WatchScope, subject: Subject) -> Option<(Action, Target)> {
    match (watch, subject) {
        (WatchScope::Installation, Subject::Installation) => {
            Some((GET_INSTALLATION.action(), Target::Installation))
        }
        (_, Subject::Installation | Subject::Account(_)) => None,
        (watch, Subject::Object(object)) => {
            let target = Target::Object(object);
            let (org, project) = target.scopes();
            let matches_scope = match watch {
                WatchScope::Installation => matches!(
                    object.collection,
                    Collection::Nodes | Collection::Organisations
                ),
                WatchScope::Organisation { organisation_id } => org == Some(organisation_id),
                WatchScope::Project { project: requested } => project == Some(requested),
            };
            matches_scope.then_some((object.collection.read_action(), target))
        }
    }
}

#[cfg(test)]
mod cluster_tests;
