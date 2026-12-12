use crate::{
    apply, read_view, scan_changes, Actor, Applied, Collection, Command, ErrorCode, Object,
    Organisation, Outcome, PasswordHash, ProjectScope, Reader, Record, RecordKey, Resource,
    Session, Timestamp, Version,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    sync::Mutex,
};
use uuid::Uuid;

pub const DEFAULT_PAGE_SIZE: u16 = 50;
pub const MAX_PAGE_SIZE: u16 = 200;
pub const PHASE_ZERO_CHANGE_RETENTION: usize = 4096;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WatchScope {
    Installation,
    Organisation { organisation_id: Uuid },
    Project { project: ProjectScope },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchGrant {
    pub membership_revision: Cursor,
    pub scope_revision: Cursor,
    pub organisation_revision: Cursor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scope {
    pub actor: Actor,
    pub at: Timestamp,
    pub watch: WatchScope,
    pub grant: WatchGrant,
    pub limit: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Subject {
    Installation,
    Object(Object),
    Account(Uuid),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "Keep the public change payload inline and avoid allocating for every upsert"
)]
pub enum Change {
    Upsert {
        resource: Resource,
    },
    /// Persisted as installation-only, delivered as an ordinary upsert.
    OwnerSetupCompleted {
        organisation: Organisation,
    },
    Delete {
        version: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChangeRecord {
    pub cursor: Cursor,
    pub subject: Subject,
    pub change: Change,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Batch {
    pub records: Vec<ChangeRecord>,
    pub cursor: Cursor,
    pub more: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Query {
    pub actor: Actor,
    pub at: Timestamp,
    pub kind: QueryKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QueryKind {
    Ingress(crate::IngressQuery),
    Hostname(crate::HostnameQuery),
    ServicePlacement {
        object: Object,
        replica: u16,
        time: crate::PlacementTime,
    },
    RemoteDispatch {
        after: Option<Uuid>,
        enrolment_key: String,
        controller: crate::NodeActor,
        time: crate::PlacementTime,
    },
    PlanVolume {
        object: Object,
    },
    VolumeRecovery {
        object: Object,
    },
    VolumeCopy {
        object: Object,
    },
    VolumeEngineFloor {
        volume_id: Uuid,
    },
    VolumeEngineFloors {
        after: Option<Uuid>,
        limit: u16,
    },
    Get(Subject),
    List {
        collection: Collection,
        after: Option<Uuid>,
        limit: u16,
    },
    GrantCandidates {
        project: ProjectScope,
        after: Option<Uuid>,
        limit: u16,
    },
    Me,
    /// Validate an Actor::Setup credential before preparing a redemption.
    CheckSetup,
    /// Phase 0 has exactly one local node. Only internal actors may query it.
    LocalNode {
        node_id: Uuid,
    },
    LocalCluster,
    NodeUsage {
        node_id: Uuid,
    },
    JoinMaterial,
    PermanentReconcile {
        after: Option<Uuid>,
        limit: u16,
    },
    ServiceEndpoints {
        object: Object,
        consumer: Option<crate::PermanentWork>,
        after: Option<crate::ServiceEndpointCursor>,
        limit: u16,
    },
    ProjectEndpoints {
        consumer: crate::PermanentWork,
    },
    PermanentRunScan {
        after: Option<Uuid>,
    },
    PermanentScanAfter {
        after: Option<Uuid>,
        runs: bool,
    },
    PermanentExecution {
        object: Object,
        replica: u16,
    },
    PermanentCleanupRun {
        work: crate::PermanentWork,
    },
    Clock,
    LeaseKeyPrevious {
        scope: crate::LeaseScope,
    },
    LeaseTarget {
        scope: crate::LeaseScope,
        verifier: crate::Verifier,
    },
    /// Validate a bulk capability hop against the current committed lease.
    BulkLease {
        control: crate::NodeActor,
        target: crate::LeaseTarget,
        verifier: crate::Verifier,
    },
    /// A live lease with no outstanding termination notice.
    LifecycleLeaseTarget {
        scope: crate::LeaseScope,
        verifier: crate::Verifier,
    },
    EphemeralPolicy(crate::EphemeralScope),
    EphemeralCeiling {
        organisation_id: Uuid,
    },
    EphemeralQueue,
    ExplainEphemeral {
        project: crate::ProjectScope,
        request_id: Uuid,
    },
    PlanEphemeralAdmission,
    NodeDefaults,
    ExplainPlacement(crate::PlacementRequest),
    PlanPlacement {
        workload_id: Uuid,
        request: crate::PlacementRequest,
    },
    AssignmentNode {
        workload_id: Uuid,
    },
    CapacityLedger {
        node: crate::NodeActor,
    },
    /// Local status and bootstrap cleanup, available only to the daemon.
    LocalInstallationStatus {
        setup: Option<crate::Verifier>,
    },
    Login {
        account_id: Uuid,
    },
    Session,
    WatchCheckpoint(WatchScope),
    /// The recorded outcome of this command's operation, if it committed.
    /// Runs the same authentication, authorisation and receipt lookup as
    /// apply and changes nothing.
    Replay(Box<crate::CommandV2>),
    HostContact {
        node: crate::NodeActor,
    },
    LeaseAdmission {
        execution_generation: Uuid,
    },
    ContainerFenceFloor {
        node: crate::NodeActor,
        executions: Vec<Uuid>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Page {
    pub items: Vec<Resource>,
    pub next_after: Option<Uuid>,
    pub watch: Option<(WatchScope, WatchGrant)>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantCandidate {
    pub membership_id: Uuid,
    pub display_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantCandidatePage {
    pub items: Vec<GrantCandidate>,
    pub next_after: Option<Uuid>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum View {
    IngressLimits(crate::IngressLimits),
    IngressAddresses(Vec<std::net::IpAddr>),
    IngressDelegation(Vec<crate::IngressPortRange>),
    IngressPermission(bool),
    IngressStatus(crate::IngressStatus),
    HostnameLimits(crate::HostnameLimits),
    HostnameStatus(Box<crate::HostnameStatus>),
    HostnameVerificationReplay,
    HostnameOrder {
        claim: Box<crate::HostnameClaim>,
        order: Option<Box<crate::HostnameOrder>>,
        certificate: Option<crate::HostnameCertificate>,
    },
    HostnameOrderWork {
        routes: Vec<Object>,
        next_after: Option<Uuid>,
    },
    HostnameAcmeAccount(Option<Box<crate::HostnameAcmeAccount>>),
    HostnameWrappingKey(crate::HostnameWrappingKeyStatus),
    HostnameIngressCertificate {
        hostname: String,
        material: Box<crate::HostnameCertificateMaterial>,
    },
    HostnameChallenge {
        status: Box<crate::HostnameStatus>,
        cooling_down: bool,
        ownership_epoch: crate::Version,
        observed_at: Timestamp,
    },
    SharedWebListeners(crate::SharedWebListeners),
    ServicePlacement {
        images_pinned: bool,
        registry_allowed: bool,
        decision: crate::PlacementDecision,
    },
    RemoteDispatch {
        dispatch: Option<Box<crate::RemoteDispatch>>,
        next_after: Option<Uuid>,
    },
    VolumeAllocation(Option<crate::VolumeAllocation>),
    VolumeRecovery(crate::VolumeRecovery),
    VolumeEngineFloor(Option<crate::VolumeEngineFloor>),
    VolumeEngineFloors(crate::VolumeEngineFloorPage),
    VolumeCopy {
        volume: Box<crate::Volume>,
        copy: Option<Box<crate::VolumeCopy>>,
    },
    Resource(Resource),
    Me(Me),
    SetupUsable,
    PermanentReconcile {
        items: Vec<crate::PermanentReconcileItem>,
        next_after: Option<Uuid>,
    },
    PermanentExecution(Box<crate::PermanentExecution>),
    PermanentCleanupRun {
        run: crate::PermanentRun,
        revision: Version,
        reported: bool,
    },
    PermanentScanAfter(Option<Uuid>),
    ServiceEndpoints(crate::ServiceEndpointPage),
    ProjectEndpoints(crate::ProjectEndpointSnapshot),
    PermanentRunScan {
        work: Option<crate::PermanentWork>,
        next_after: Option<Uuid>,
    },
    Clock(Timestamp),
    LeaseKeyPrevious(Option<crate::Fingerprint>),
    LeaseTarget(crate::LeaseTarget),
    BulkLease(Result<Timestamp, crate::BulkLeaseRefusal>),
    LocalCluster {
        installation_id: Uuid,
        nodes: Vec<crate::Node>,
    },
    NodeUsage(crate::NodeUsage),
    JoinMaterial(crate::JoinMaterial),
    CapacityLedger(crate::CapacityLedger),
    EphemeralPolicy(crate::EphemeralPolicy),
    EphemeralQueue(crate::EphemeralQueueSummary),
    EphemeralPlacement(crate::EphemeralPlacement),
    EphemeralAdmission(Option<crate::EphemeralAdmission>),
    Placement(crate::PlacementExplanation),
    PlacementDecision(crate::PlacementDecision),
    AssignmentNode(Option<crate::NodeActor>),
    LocalInstallationStatus {
        name: String,
        setup_active: bool,
    },
    Page(Page),
    GrantCandidates(GrantCandidatePage),
    Login {
        account_id: Uuid,
        version: u64,
        password: PasswordHash,
    },
    Session(Session),
    WatchCheckpoint(WatchGrant),
    Replay(Option<Outcome>),
    HostContact(Option<crate::HostContact>),
    LeaseAdmission(Option<crate::LeaseAdmission>),
    ContainerFenceFloor(Vec<Uuid>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    pub account: crate::Account,
    pub memberships: Vec<crate::OrganisationMember>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Versioned<T> {
    /// Position of the change stream in the same snapshot as the view.
    pub cursor: Cursor,
    pub value: T,
}

/// Transport, transaction or pre-append admission failure. When status is
/// uncertain, retry the same operation ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreError {
    Unavailable,
    Corrupt,
    /// Rejected before append because a loss prefix is holding log space.
    LossRetentionFull,
}

pub type StorageResult<T> = Result<T, StoreError>;
pub type ReadResult<T> = StorageResult<Result<T, ErrorCode>>;

/// All reads (including changes) acquire a linearizable barrier before opening
/// their read snapshot. Committed rejections are ordinary proposal outcomes.
pub trait Store: Send + Sync {
    /// Whether this store can commit ticks through its local clock driver.
    fn ephemeral_clock_available(&self) -> impl Future<Output = StorageResult<bool>> + Send {
        std::future::ready(Ok(false))
    }

    fn propose(&self, command: Command) -> impl Future<Output = StorageResult<Outcome>> + Send;
    /// A service endpoint read requires clock authority. Refuse it with
    /// `ServiceClockUnavailable` if this store cannot commit ticks.
    fn read(&self, query: Query) -> impl Future<Output = ReadResult<Versioned<View>>> + Send;
    fn changes(
        &self,
        scope: Scope,
        cursor: Cursor,
    ) -> impl Future<Output = ReadResult<Batch>> + Send;
}

impl From<Applied> for Outcome {
    fn from(value: Applied) -> Self {
        Self::V1(value)
    }
}

#[derive(Default)]
pub struct MemoryStore {
    state: Mutex<MemoryTransaction>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MemoryTransaction {
    rows: BTreeMap<RecordKey, Record>,
    changes: VecDeque<ChangeRecord>,
    cursor: Cursor,
    floor: Cursor,
}

#[cfg(any(test, feature = "testing"))]
impl MemoryTransaction {
    pub(crate) fn rows(&self) -> &BTreeMap<RecordKey, Record> {
        &self.rows
    }

    pub(crate) fn from_rows(rows: impl IntoIterator<Item = (RecordKey, Record)>) -> Self {
        Self {
            rows: rows.into_iter().collect(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
impl MemoryTransaction {
    /// Every row except receipts, their pruning schedule and the clock, so a
    /// test can assert that a refused or replayed command changed nothing.
    pub(crate) fn domain_rows(&self) -> BTreeMap<RecordKey, Record> {
        self.rows
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key,
                    RecordKey::Receipt(_)
                        | RecordKey::ReceiptQueue(_)
                        | RecordKey::BudgetReceipt(..)
                        | RecordKey::Maintenance
                        | RecordKey::PruneQueue(_)
                        | RecordKey::SchedulerMaintenance
                        | RecordKey::SchedulerPruneQueue(_)
                )
            })
            .map(|(key, row)| (key.clone(), row.clone()))
            .collect()
    }
}

impl Reader for MemoryTransaction {
    fn get(&self, key: &RecordKey) -> StorageResult<Option<Record>> {
        Ok(self.rows.get(key).cloned())
    }

    fn objects(
        &self,
        collection: Collection,
        after: Option<Uuid>,
        limit: usize,
    ) -> StorageResult<Vec<(Object, Record)>> {
        let start = RecordKey::Subject(Subject::Object(Object {
            collection,
            id: after.unwrap_or(Uuid::nil()),
        }));
        Ok(self.rows.range(start..).take_while(|(key, _)| matches!(key, RecordKey::Subject(Subject::Object(object)) if object.collection == collection)).filter_map(|(key, row)| match key {
            RecordKey::Subject(Subject::Object(object))
                if object.collection == collection && after != Some(object.id) =>
                    Some((*object, row.clone())),
            _ => None,
        }).take(limit).collect())
    }

    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)> {
        Ok((self.floor, self.cursor))
    }

    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>> {
        Ok(self
            .changes
            .iter()
            .filter(|record| record.cursor > after)
            .take(limit)
            .cloned()
            .collect())
    }
}

impl crate::Transaction for MemoryTransaction {
    fn put(&mut self, key: RecordKey, record: Record) -> StorageResult<()> {
        if record == Record::Pruned {
            self.rows.remove(&key);
        } else {
            self.rows.insert(key, record);
        }
        Ok(())
    }

    fn append_change(&mut self, subject: Subject, change: Change) -> StorageResult<()> {
        self.cursor.0 = self.cursor.0.checked_add(1).ok_or(StoreError::Corrupt)?;
        self.changes.push_back(ChangeRecord {
            cursor: self.cursor,
            subject,
            change,
        });
        if self.changes.len() > PHASE_ZERO_CHANGE_RETENTION {
            self.floor = self.changes.pop_front().expect("retention exceeded").cursor;
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "testing"))]
impl MemoryStore {
    /// Change the grants of a fixture key without changing its identity.
    pub fn set_fixture_project_key_actions(
        &self,
        project: ProjectScope,
        id: Uuid,
        actions: Vec<crate::KeyAction>,
    ) {
        let subject = crate::Subject::Object(Object {
            collection: Collection::ProjectKeys { project },
            id,
        });
        let mut state = self.state.lock().expect("fixture store");
        let Some(Record::Resource(Resource::ProjectKey(key))) =
            state.rows.get_mut(&RecordKey::Subject(subject))
        else {
            panic!("missing fixture project key");
        };
        key.actions = actions;
    }

    pub(crate) fn advance_fixture_clock(&self, at: Timestamp) -> StorageResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| crate::StoreError::Unavailable)?;
        let mut tx = state.clone();
        crate::apply::advance_fixture_clock(&mut tx, at)?;
        crate::apply::assert_invariants(&tx, &"a fixture clock step");
        *state = tx;
        Ok(())
    }
}

impl Store for MemoryStore {
    async fn ephemeral_clock_available(&self) -> StorageResult<bool> {
        Ok(true)
    }

    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let mut tx = self.state.lock().map_err(|_| StoreError::Unavailable)?;
        let mut candidate = tx.clone();
        let outcome = apply(&mut candidate, command)?;
        // Every test and fixture proposal is checked against the whole
        // ephemeral and permanent state, as the domain tests check each
        // applied command.
        #[cfg(any(test, feature = "testing"))]
        crate::apply::assert_invariants(&candidate, &outcome);
        *tx = candidate;
        Ok(outcome)
    }

    async fn read(&self, query: Query) -> ReadResult<Versioned<View>> {
        let tx = self.state.lock().map_err(|_| StoreError::Unavailable)?;
        read_view(&*tx, query)
    }

    async fn changes(&self, scope: Scope, cursor: Cursor) -> ReadResult<Batch> {
        let tx = self.state.lock().map_err(|_| StoreError::Unavailable)?;
        scan_changes(&*tx, scope, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CommandV2, CredentialKind, HostPlatform, Maintenance, Mutation, NodeInventory, SetupGrant,
    };
    use std::task::{Context, Poll, Waker};

    #[test]
    fn memory_proposal_rolls_back_after_writes() {
        // Initialisation writes the resources and their changes before it
        // schedules setup pruning. Force that final step to fail.
        let mut initial = MemoryTransaction::default();
        initial.rows.insert(
            RecordKey::Maintenance,
            Record::Maintenance(Maintenance {
                at: 1,
                head: u64::MAX,
                tail: u64::MAX,
            }),
        );
        let store = MemoryStore {
            state: Mutex::new(initial.clone()),
        };
        let kind = CredentialKind::Setup;
        let verifier = kind.verifier(&kind.generate().unwrap()).unwrap();
        let command = Command::V2(CommandV2 {
            actor: Actor::Internal,
            at: 2,
            operation: None,
            if_match: None,
            mutation: Mutation::Initialise {
                installation_id: Uuid::from_u128(1),
                node_id: Uuid::from_u128(2),
                installation_name: "Test installation".into(),
                node_name: "Test node".into(),
                inventory: NodeInventory {
                    platform: HostPlatform::Linux,
                    architecture: "aarch64".into(),
                    logical_cpus: 1,
                    memory_bytes: 4096,
                    gpu_memory_bytes: None,
                    reported_at: 2,
                    disk: None,
                    os_name: None,
                    os_version: None,
                    virtualisation: None,
                    health: None,
                },
                operator_setup: SetupGrant {
                    id: Uuid::from_u128(3),
                    verifier,
                    expires_at: 10,
                },
            },
        });
        let mut unprotected = initial.clone();
        assert_eq!(
            apply(&mut unprotected, command.clone()),
            Err(StoreError::Corrupt)
        );
        assert_ne!(unprotected.rows, initial.rows);
        assert_ne!(unprotected.changes, initial.changes);
        assert_ne!(unprotected.cursor, initial.cursor);

        let mut proposal = std::pin::pin!(store.propose(command));
        assert_eq!(
            proposal
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(StoreError::Corrupt))
        );
        assert_eq!(*store.state.lock().unwrap(), initial);
    }
}
