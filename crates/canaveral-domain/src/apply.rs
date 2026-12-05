use crate::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod mutation;
use mutation::{mutation_access, prepare, Plan};

/// Keys define the storage indexes. Scoped IDs are always looked up with their
/// complete collection key. Credential indexes are internal and never enumerated.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RecordKey {
    Subject(Subject),
    OrganisationGrant(Uuid, Uuid),
    ProjectGrant(ProjectScope, Uuid),
    Password(Uuid),
    AccountRevision(Uuid),
    OrganisationRevision(Uuid),
    Session(Verifier),
    SessionId(Uuid, Uuid),
    BootstrapSetup,
    ProjectKey(Verifier),
    Setup(Verifier),
    PendingSetup(Object),
    Receipt(ReceiptKey),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ReceiptPrincipal {
    Account(Uuid),
    Session(Verifier),
    Setup(Verifier),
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
    Resource(Resource),
    Tombstone,
    Grant(Object),
    Password(PasswordHash),
    AccessRevision(Cursor),
    Session {
        session: Session,
        revoked: bool,
    },
    Setup(SetupRecord),
    PendingSetup(Verifier),
    Receipt {
        fingerprint: Fingerprint,
        outcome: Outcome,
    },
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

    /// Exclusive retention floor and latest committed position. Empty is (0,0).
    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)>;

    /// At most `limit` retained rows strictly after the cursor, ascending.
    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>>;
}

pub trait Transaction: Reader {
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
    Revoked,
    Internal,
    Setup { verifier: Verifier, usable: bool },
    Person { account: Uuid, operator: bool },
    Key { object: Object, read: bool },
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
            Self::Nodes | Self::Organisations => None,
            Self::OrganisationMembers { organisation_id }
            | Self::Projects { organisation_id }
            | Self::SetupCredentials { organisation_id } => Some(organisation_id),
            Self::ProjectMembers { project } | Self::ProjectKeys { project } => {
                Some(project.organisation_id)
            }
        }
    }

    pub fn project(self) -> Option<ProjectScope> {
        match self {
            Self::ProjectMembers { project } | Self::ProjectKeys { project } => Some(project),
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
            Self::Nodes => Action::ReadNode,
            Self::Organisations => Action::ReadOrganisation,
            Self::OrganisationMembers { .. } => Action::ReadOrganisationMembers,
            Self::Projects { .. } => Action::ReadProject,
            Self::ProjectMembers { .. } => Action::ReadProjectMembers,
            Self::ProjectKeys { .. } => Action::ReadProjectKeys,
            Self::SetupCredentials { .. } => Action::ReadSetupAudit,
        }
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

fn check(reader: &impl Reader, identity: Identity, action: Action, target: Target) -> Decision<()> {
    let (org, project) = target.scopes();
    let mut visible = matches!(target, Target::Public | Target::Installation);
    let principal = match identity {
        Identity::Anonymous => Principal::Anonymous,
        Identity::Revoked => Principal::RevokedSession,
        Identity::Internal => Principal::Internal,
        Identity::Setup { usable, .. } => Principal::Setup { usable },
        Identity::Key { object, read } => {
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
            }
        }
        Identity::Person { account, operator } => {
            let mut organisation_role = None;
            let mut project_role = None;
            let mut pending_first_owner = false;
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
                    if let Target::Object(
                        object @ Object {
                            collection: Collection::OrganisationMembers { .. },
                            ..
                        },
                    ) = target
                    {
                        if action == Action::IssueSetup
                            && organisation(reader, org_id)?
                                .is_some_and(|org| org.member_count == 1)
                        {
                            pending_first_owner = matches!(object_resource(reader, object)?,
                                Some(Resource::OrganisationMember(value))
                                    if value.role == OrganisationRole::Owner && value.account_id.is_none());
                        }
                    }
                } else if organisation(reader, org_id)?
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
                                Collection::Nodes => false,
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
                pending_first_owner,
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

pub fn apply(tx: &mut impl Transaction, Command::V1(command): Command) -> StorageResult<Outcome> {
    let decision = apply_command(tx, &command);
    match decision {
        Ok(outcome) => Ok(outcome),
        Err(Failure::Rejected(code)) => Ok(Applied::Rejected(code).into()),
        Err(Failure::Store(error)) => Err(error),
    }
}

fn apply_command(tx: &mut impl Transaction, command: &CommandV1) -> Decision<Outcome> {
    let identity = identify(tx, command.actor, command.at)?;
    let access = mutation_access(&command.mutation)?;
    check(tx, identity, access.action, access.target)?;
    let operation = command.operation.as_ref();
    if access.method.is_some() && operation.is_none() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let receipt_key = match (access.method, identity, operation) {
        (Some(method), Identity::Person { account, .. }, Some(operation)) => {
            Some(RecordKey::Receipt(ReceiptKey {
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
            }))
        }
        (Some(method), Identity::Setup { verifier, .. }, Some(operation)) => {
            Some(RecordKey::Receipt(ReceiptKey {
                principal: ReceiptPrincipal::Setup(verifier),
                method: method.to_owned(),
                path: access.path,
                operation_id: operation.id,
            }))
        }
        _ => None,
    };
    if let Some(key) = &receipt_key {
        if let Some(record) = tx.get(key)? {
            let Record::Receipt {
                fingerprint,
                outcome,
            } = record
            else {
                return Err(StoreError::Corrupt.into());
            };
            if Some(fingerprint) == operation.map(|op| op.fingerprint) {
                return Ok(outcome);
            }
            return Err(ErrorCode::OperationConflict.into());
        }
    }
    let plan = match prepare(tx, identity, command) {
        Ok(plan) => plan,
        Err(Failure::Rejected(code)) => Plan::new(Applied::Rejected(code)),
        Err(error) => return Err(error),
    };
    let outcome = plan.outcome.into();
    if !plan.events.is_empty() {
        let (_, Cursor(latest)) = tx.change_bounds()?;
        latest
            .checked_add(plan.events.len() as u64)
            .ok_or(StoreError::Corrupt)?;
    }
    for (key, row) in plan.writes {
        tx.put(key, row)?;
    }
    for (subject, change) in plan.events {
        tx.append_change(subject, change)?;
    }
    if let (Some(key), Some(operation)) = (receipt_key, operation) {
        tx.put(
            key,
            Record::Receipt {
                fingerprint: operation.fingerprint,
                outcome: Outcome::clone(&outcome),
            },
        )?;
    }
    Ok(outcome)
}

pub fn read_view(reader: &impl Reader, query: Query) -> ReadResult<Versioned<View>> {
    read_result(read_snapshot(reader, query))
}

fn read_snapshot(reader: &impl Reader, query: Query) -> Decision<Versioned<View>> {
    let identity = identify(reader, query.actor, query.at)?;
    let value = match query.kind {
        QueryKind::Get(Subject::Installation) => {
            check(
                reader,
                identity,
                Action::ReadInstallation,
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
            View::Resource(required(reader, object)?)
        }
        QueryKind::Get(Subject::Account(_)) => return Err(ErrorCode::NotFound.into()),
        QueryKind::List {
            collection,
            after,
            limit,
        } => View::Page(list(reader, identity, collection, after, limit)?),
        QueryKind::LocalNode => {
            check(reader, identity, Action::Internal, Target::Public)?;
            let nodes = reader.objects(Collection::Nodes, None, 2)?;
            match nodes.as_slice() {
                [(_, Record::Resource(Resource::Node(node)))] => {
                    View::Resource(Resource::Node(node.clone()))
                }
                [] => return Err(ErrorCode::NotFound.into()),
                _ => return Err(StoreError::Corrupt.into()),
            }
        }
        QueryKind::Me => {
            check(reader, identity, Action::ReadMe, Target::Public)?;
            let Identity::Person { account, .. } = identity else {
                return Err(StoreError::Corrupt.into());
            };
            View::Resource(resource(reader, Subject::Account(account))?.ok_or(StoreError::Corrupt)?)
        }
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
            check(reader, identity, Action::ReadMe, Target::Public)?;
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

fn list(
    reader: &impl Reader,
    identity: Identity,
    collection: Collection,
    after: Option<Uuid>,
    limit: u16,
) -> Decision<Page> {
    let limit = page_size(limit)?;
    let action = match collection {
        Collection::Organisations => Action::ListOrganisations,
        Collection::Projects { .. } => Action::ListProjects,
        _ => collection.read_action(),
    };
    check(reader, identity, action, collection.target())?;
    if let Some(project) = collection.project() {
        required(reader, project_object(project))?;
    } else if let Some(org) = collection.organisation() {
        required(reader, obj(Collection::Organisations, org))?;
    }

    let watch = match collection {
        Collection::Nodes => Some(WatchScope::Installation),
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
        Collection::ProjectMembers { project } | Collection::ProjectKeys { project } => {
            Some(WatchScope::Project { project })
        }
    }
    .map(|scope| check_watch(reader, identity, scope).map(|grant| (scope, grant)))
    .transpose()?;
    let mut items = Vec::new();
    let mut last = None;
    let mut scan_after = after;
    loop {
        let rows = reader.objects(collection, scan_after, MAX_PAGE_SIZE.into())?;
        let done = rows.len() < MAX_PAGE_SIZE.into();
        for (object, row) in rows {
            scan_after = Some(object.id);
            let Record::Resource(value) = row else {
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

fn check_watch(
    reader: &impl Reader,
    identity: Identity,
    scope: WatchScope,
) -> Decision<WatchGrant> {
    let (action, target) = match scope {
        WatchScope::Installation => (Action::WatchInstallation, Target::Installation),
        WatchScope::Organisation { organisation_id } => (
            Action::WatchOrganisation,
            Target::Organisation(organisation_id),
        ),
        WatchScope::Project { project } => (Action::WatchProject, Target::Project(project)),
    };
    check(reader, identity, action, target)?;
    if let WatchScope::Project { project } = scope {
        required(reader, project_object(project))?;
    }
    let account_revision = match identity {
        Identity::Person { account, .. } => {
            access_revision(reader, RecordKey::AccountRevision(account))?
        }
        _ => Cursor::default(),
    };
    let organisation_revision = match target.scopes().0 {
        Some(id) => access_revision(reader, RecordKey::OrganisationRevision(id))?,
        None => Cursor::default(),
    };
    Ok(WatchGrant {
        account_revision,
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
    let identity = identify(reader, scope.actor, scope.at)?;
    if check_watch(reader, identity, scope.watch)? != scope.grant {
        return Err(ErrorCode::Forbidden.into());
    }
    let limit = page_size(scope.limit)?;
    let (floor, high_water) = reader.change_bounds()?;
    if cursor < floor
        || cursor < scope.grant.account_revision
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
        for record in rows {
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
            Some((Action::ReadInstallation, Target::Installation))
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
