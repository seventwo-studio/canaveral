use crate::{
    apply, read_view, scan_changes, Actor, Applied, Collection, Command, ErrorCode, Object,
    Outcome, PasswordHash, ProjectScope, Reader, Record, RecordKey, Resource, Session, Timestamp,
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
pub enum Change {
    Upsert { resource: Resource },
    Delete { version: u64 },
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
    Get(Subject),
    List {
        collection: Collection,
        after: Option<Uuid>,
        limit: u16,
    },
    Me,
    /// Phase 0 has exactly one local node. Only internal actors may query it.
    LocalNode,
    /// Local status and bootstrap cleanup, available only to the daemon.
    LocalInstallationStatus {
        setup: Option<crate::Verifier>,
    },
    Login {
        account_id: Uuid,
    },
    Session,
    WatchCheckpoint(WatchScope),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Page {
    pub items: Vec<Resource>,
    pub next_after: Option<Uuid>,
    pub watch: Option<(WatchScope, WatchGrant)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum View {
    Resource(Resource),
    Me(Me),
    LocalInstallationStatus {
        name: String,
        setup_active: bool,
    },
    Page(Page),
    Login {
        account_id: Uuid,
        version: u64,
        password: PasswordHash,
    },
    Session(Session),
    WatchCheckpoint(WatchGrant),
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

/// Transport/transaction failure. The daemon should treat a failed proposal as
/// having unknown commit status and retry with the original operation ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreError {
    Unavailable,
    Corrupt,
}

pub type StorageResult<T> = Result<T, StoreError>;
pub type ReadResult<T> = StorageResult<Result<T, ErrorCode>>;

/// All reads (including changes) acquire a linearizable barrier before opening
/// their read snapshot. Committed rejections are ordinary proposal outcomes.
pub trait Store: Send + Sync {
    fn propose(&self, command: Command) -> impl Future<Output = StorageResult<Outcome>> + Send;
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

#[derive(Default)]
struct MemoryTransaction {
    rows: BTreeMap<RecordKey, Record>,
    changes: VecDeque<ChangeRecord>,
    cursor: Cursor,
    floor: Cursor,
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

impl Store for MemoryStore {
    async fn propose(&self, command: Command) -> StorageResult<Outcome> {
        let mut tx = self.state.lock().map_err(|_| StoreError::Unavailable)?;
        apply(&mut *tx, command)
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
