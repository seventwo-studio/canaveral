use super::*;
use canaveral_domain::{
    testing::store_conformance_at_with_clock, Actor, Collection, CredentialKind, Fingerprint,
    HostPlatform, Installation, KeyAction, NodeInventory, Object, Operation, PasswordHash,
    PermanentKind, ProjectScope, QueryKind, Reader, ReceiptKey, ReceiptPrincipal, Record,
    RecordKey, Resource, SetupGrant, Subject, Verifier, RECEIPT_QUOTA, RECEIPT_REPLAY_WINDOW,
};
use futures_util::{stream, StreamExt};
use records::Rows;
use rusqlite::Connection;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::{Child, Command as Process, Stdio},
    sync::mpsc,
    thread,
    time::Instant,
};
use tempfile::tempdir;

const AT: u64 = 10;
const PASSWORD: &str = "Canaveral fixture password / never used outside this test";
const TOKEN_BODY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const TENANT_TOKEN_BODY: &str = "ASNFZ4mrze8BI0VniavN7wABAgMEBQYHCAkKCwwNDg8";
const FIRST_ACKS: u64 = 3;

fn token(kind: CredentialKind) -> String {
    format!("{}{TOKEN_BODY}", kind.prefix())
}

fn verifier(kind: CredentialKind) -> Verifier {
    kind.verifier(&token(kind)).unwrap()
}

pub(super) fn operator() -> Actor {
    Actor::Session(verifier(CredentialKind::Session))
}

fn operator_id() -> Uuid {
    verifier(CredentialKind::Setup).setup_account_id()
}

pub(super) fn command(
    actor: Actor,
    seq: u64,
    if_match: Option<u64>,
    mutation: Mutation,
) -> Command {
    Command::V2(canaveral_domain::CommandV2 {
        actor,
        at: AT,
        operation: Some(Operation {
            id: Uuid::from_u128(seq.into()),
            fingerprint: Fingerprint::of(&serde_json::to_vec(&(if_match, &mutation)).unwrap()),
        }),
        if_match,
        mutation,
    })
}

pub(super) fn initialise(identity: Identity) -> Command {
    command(
        Actor::Internal,
        0,
        None,
        Mutation::Initialise {
            installation_id: identity.installation_id,
            node_id: identity.node_id,
            installation_name: "Initial installation".into(),
            node_name: "Test node".into(),
            inventory: NodeInventory {
                platform: HostPlatform::Linux,
                architecture: "aarch64".into(),
                logical_cpus: 1,
                memory_bytes: 4096,
                gpu_memory_bytes: None,
                reported_at: AT,
                disk: None,
                os_name: None,
                os_version: None,
                virtualisation: None,
                health: None,
            },
            operator_setup: SetupGrant {
                id: Uuid::from_u128(10),
                verifier: verifier(CredentialKind::Setup),
                expires_at: AT + 100,
            },
        },
    )
}

/// Runs the domain's ephemeral invariant check over every record in `tx`.
pub(crate) fn assert_ephemeral_invariants(
    tx: &rusqlite::Transaction<'_>,
    after: &canaveral_domain::Outcome,
) {
    use canaveral_domain::{Record, RecordKey};
    let mut statement = tx.prepare("SELECT key, data FROM records").unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .unwrap()
        .map(|row| {
            let (key, data) = row.unwrap();
            (
                database::decode::<RecordKey>(&key).unwrap(),
                database::decode::<Record>(&data).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    canaveral_domain::testing::assert_ephemeral_invariants(rows, after);
}

async fn seed_clock(store: &SqliteStore, at: u64) {
    store
        .database
        .run(move |handle| {
            let transaction = handle
                .connection
                .unchecked_transaction()
                .map_err(database::sql_error)?;
            let mut rows = Rows::new(&transaction, None);
            canaveral_domain::testing::advance_fixture_clock(&mut rows, at)?;
            transaction.commit().map_err(database::sql_error)
        })
        .await
        .unwrap();
}

pub(super) async fn bootstrap(store: &SqliteStore) {
    let Outcome::V1(Applied::Resource(Resource::Node(node))) =
        store.propose(initialise(store.identity())).await.unwrap()
    else {
        panic!("initialise did not return the node");
    };
    assert_eq!(node.id, store.identity().node_id);
    redeem(store, verifier(CredentialKind::Setup)).await;
    sign_in(store, operator_id(), verifier(CredentialKind::Session)).await;
}

async fn redeem(store: &SqliteStore, setup: Verifier) {
    let result = store
        .propose(command(
            Actor::Setup(setup),
            1,
            None,
            Mutation::RedeemSetup {
                account_id: setup.setup_account_id(),
                display_name: "Test account".into(),
                password: PasswordHash::prepare(PASSWORD).unwrap(),
            },
        ))
        .await;
    assert!(matches!(
        result,
        Ok(Outcome::V1(Applied::Resource(Resource::Account(_))))
    ));
}

async fn sign_in(store: &SqliteStore, account_id: Uuid, session: Verifier) {
    let result = store
        .propose(command(
            Actor::Internal,
            1,
            None,
            Mutation::SignIn {
                account_id,
                checked_version: 1,
                session_id: Uuid::from_u128(1),
                verifier: session,
                expires_at: AT + 100,
            },
        ))
        .await;
    assert!(matches!(result, Ok(Outcome::V1(Applied::Session(_)))));
}

/// A sign-in for the operator account with a fresh session.
pub(super) fn sign_in_command(seq: u64) -> Command {
    let session: Verifier =
        serde_json::from_value(serde_json::to_value([seq as u8; 32]).unwrap()).unwrap();
    command(
        Actor::Internal,
        seq,
        None,
        Mutation::SignIn {
            account_id: operator_id(),
            checked_version: 1,
            session_id: Uuid::from_u128(seq.into()),
            verifier: session,
            expires_at: AT + 100,
        },
    )
}

/// The internal command the leader-command tests register as proof-only.
pub(super) fn leader_test_command() -> Command {
    sign_in_command(6_200)
}

pub(super) fn edit(seq: u64) -> Command {
    command(
        operator(),
        seq,
        Some(seq),
        Mutation::EditInstallation {
            name: edit_name(seq),
        },
    )
}

fn edit_name(seq: u64) -> String {
    format!("Installation edit {seq}")
}

fn installed(outcome: Outcome) -> Installation {
    let Outcome::V1(Applied::Resource(Resource::Installation(value))) = outcome else {
        panic!("operation did not return an installation");
    };
    value
}

pub(super) async fn read_installation(store: &SqliteStore) -> Versioned<View> {
    store
        .read(Query {
            actor: operator(),
            at: AT,
            kind: QueryKind::Get(Subject::Installation),
        })
        .await
        .unwrap()
        .unwrap()
}

async fn open(path: &Path) -> SqliteStore {
    SqliteStore::open(path, OpenOptions::default())
        .await
        .unwrap()
}

pub(super) async fn create(path: &Path) -> SqliteStore {
    SqliteStore::create(path, OpenOptions::default())
        .await
        .unwrap()
}

#[tokio::test]
async fn domain_conformance() {
    let directory = tempdir().unwrap();
    // The conformance fixture submits Initialise with these explicit IDs.
    let id = Uuid::from_u128(1);
    let store = SqliteStore::create(
        directory.path().join("store.db"),
        OpenOptions {
            installation_id: Some(id),
            node_id: Some(id),
        },
    )
    .await
    .unwrap();
    store_conformance_at_with_clock(&store, AT, seed_clock).await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_store_ingress_conforms() {
    let directory = tempdir().unwrap();
    let id = Uuid::from_u128(1);
    let store = SqliteStore::create(
        directory.path().join("store.db"),
        OpenOptions {
            installation_id: Some(id),
            node_id: Some(id),
        },
    )
    .await
    .unwrap();
    canaveral_domain::testing::ingress_conformance(&store, AT).await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn operator_setup_rotation_is_durable_and_single_use() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    store.propose(initialise(store.identity())).await.unwrap();

    let original = verifier(CredentialKind::Setup);
    let replacement = CredentialKind::Setup
        .verifier(&format!(
            "{}{TENANT_TOKEN_BODY}",
            CredentialKind::Setup.prefix()
        ))
        .unwrap();
    let refresh = command(
        Actor::Internal,
        2,
        None,
        Mutation::RefreshOperatorSetup {
            setup: SetupGrant {
                id: Uuid::from_u128(11),
                verifier: replacement,
                expires_at: AT + 100,
            },
        },
    );
    assert_eq!(
        store.propose(refresh.clone()).await.unwrap(),
        Applied::Empty.into()
    );
    store.shutdown().await.unwrap();

    let store = open(&path).await;
    for (verifier, expected) in [(original, false), (replacement, true)] {
        let result = store
            .read(Query {
                actor: Actor::Setup(verifier),
                at: AT,
                kind: QueryKind::CheckSetup,
            })
            .await
            .unwrap();
        if expected {
            assert!(matches!(result.unwrap().value, View::SetupUsable));
        } else {
            assert_eq!(result, Err(ErrorCode::InvalidCredentials));
        }
    }
    redeem(&store, replacement).await;
    assert_eq!(
        store.propose(refresh).await.unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into()
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_after_commit() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    let identity = store.identity();
    bootstrap(&store).await;
    assert_eq!(installed(store.propose(edit(1)).await.unwrap()).version, 2);
    let view = read_installation(&store).await;
    let health = store.health().await.unwrap();
    assert_eq!(health.schema_version, database::SCHEMA_VERSION);
    assert!(health.raft_running);
    assert!(health.size_bytes > 0);
    store.shutdown().await.unwrap();

    let reopened = open(&path).await;
    assert_eq!(reopened.identity(), identity);
    assert_eq!(read_installation(&reopened).await, view);
    assert!(reopened.health().await.unwrap().last_applied >= health.last_applied);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_releases_duplicated_lock() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    // dup retains the same flock owner as a descriptor inherited across fork.
    let inherited = store
        .database
        .run(|handle| Ok(handle.duplicate_lock().unwrap()))
        .await
        .unwrap();
    assert_eq!(
        SqliteStore::open(&path, OpenOptions::default()).await.err(),
        Some(OpenError::InUse)
    );
    store.shutdown().await.unwrap();

    let reopened = open(&path).await;
    drop(inherited);
    assert_eq!(
        SqliteStore::open(&path, OpenOptions::default()).await.err(),
        Some(OpenError::InUse)
    );
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicate_command() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;

    let first = store.propose(edit(1)).await.unwrap();
    let stale = command(
        operator(),
        3,
        Some(1),
        Mutation::EditInstallation {
            name: "Stale edit".into(),
        },
    );
    let stale_outcome: Outcome = Applied::Rejected(ErrorCode::VersionConflict).into();
    assert_eq!(store.propose(stale.clone()).await.unwrap(), stale_outcome);
    assert_eq!(installed(store.propose(edit(2)).await.unwrap()).version, 3);
    let view = read_installation(&store).await;
    store.shutdown().await.unwrap();

    let reopened = open(&path).await;
    assert_eq!(reopened.propose(edit(1)).await.unwrap(), first);
    assert_eq!(reopened.propose(stale).await.unwrap(), stale_outcome);
    let changed = command(
        operator(),
        1,
        Some(3),
        Mutation::EditInstallation {
            name: "Changed intent".into(),
        },
    );
    assert_eq!(
        reopened.propose(changed).await.unwrap(),
        Applied::Rejected(ErrorCode::OperationConflict).into()
    );
    assert_eq!(read_installation(&reopened).await, view);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn foreign_or_newer_store_refused() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    assert_eq!(
        SqliteStore::open(&path, OpenOptions::default()).await.err(),
        Some(OpenError::InUse)
    );
    let identity = store.identity();
    let foreign = Uuid::new_v4();
    let foreign_identity = Identity {
        node_id: foreign,
        ..identity
    };
    assert_eq!(
        store.propose(initialise(foreign_identity)).await,
        Ok(Applied::Rejected(ErrorCode::InvalidRequest).into())
    );
    store.shutdown().await.unwrap();

    let options = OpenOptions {
        node_id: Some(foreign),
        ..OpenOptions::default()
    };
    assert_eq!(
        SqliteStore::open(&path, options).await.err(),
        Some(OpenError::ForeignNode {
            expected: foreign,
            found: identity.node_id
        })
    );

    let db = Connection::open(&path).unwrap();
    let newer = database::SCHEMA_VERSION + 1;
    db.pragma_update(None, "user_version", newer).unwrap();
    drop(db);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        SqliteStore::open(&path, OpenOptions::default()).await.err(),
        Some(OpenError::NewerSchema {
            found: newer,
            supported: database::SCHEMA_VERSION,
        })
    );
    assert!(bytes == fs::read(&path).unwrap());

    // Each prototype format must be refused before replay.
    for (schema, found) in [
        (2, 1),
        (2, 2),
        (4, 2),
        (5, 2),
        (6, 3),
        (7, 4),
        (8, 5),
        (9, 6),
        (10, 7),
        (35, 32),
        (36, 33),
        (37, 34),
        (38, 35),
        (38, 36),
        (39, 35),
        (39, 36),
        (39, 37),
        (40, 36),
        (40, 37),
        (40, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 37),
        (39, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 36),
        (38, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 35),
        (42, 39),
        (42, 38),
        (42, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 39),
        (41, 38),
        (41, 37),
        (41, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 38),
        (database::SCHEMA_VERSION, 34),
        (18, 15),
        (36, database::RAFT_FORMAT),
        (35, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 32),
        (database::SCHEMA_VERSION, 33),
        (37, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 7),
        (database::SCHEMA_VERSION, 6),
        (database::SCHEMA_VERSION, 5),
        (11, 8),
        (19, 16),
        (20, 17),
        (21, 18),
        (22, 19),
        (23, 20),
        (43, 40),
        (44, 41),
        (45, 42),
        (46, 43),
        (47, 44),
        (48, 45),
        (49, 46),
        (49, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 46),
        (48, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 45),
        (47, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 44),
        (44, database::RAFT_FORMAT),
        (database::SCHEMA_VERSION, 41),
        (database::SCHEMA_VERSION, 1),
        (database::SCHEMA_VERSION, 2),
        (database::SCHEMA_VERSION, 3),
        (database::SCHEMA_VERSION, 4),
        (database::SCHEMA_VERSION, 99),
    ] {
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "user_version", schema).unwrap();
        db.execute("UPDATE identity SET raft_format = ?1", [found])
            .unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        let error = SqliteStore::open(&path, OpenOptions::default())
            .await
            .err()
            .unwrap();
        assert_eq!(
            error,
            OpenError::UnsupportedRaftFormat {
                found_schema: schema,
                expected_schema: database::SCHEMA_VERSION,
                found_format: found,
                expected_format: database::RAFT_FORMAT,
            }
        );
        assert_eq!(error.to_string(), format!(
            "store has schema {schema} and Raft format {found}, expected schema 50 and Raft format 47. Recreate the store in a fresh state directory."
        ));
        if [(22, 19), (23, 20)].contains(&(schema, found)) {
            use crate::replication::{MemoryNetwork, PeerIdentity, ReplicationOptions, TokioClock};
            let marker = StoreMarker {
                installation_id: identity.installation_id,
                node_id: identity.node_id,
                epoch: 1,
            };
            let peer = PeerIdentity::from_marker(marker, 1);
            let network = MemoryNetwork::new(1, std::sync::Arc::new(TokioClock));
            let options = ReplicationOptions::new(network.attach(peer).unwrap());
            assert_eq!(
                SqliteStore::open_replicated(&path, marker, options)
                    .await
                    .err(),
                Some(OpenError::UnsupportedRaftFormat {
                    found_schema: schema,
                    expected_schema: database::SCHEMA_VERSION,
                    found_format: found,
                    expected_format: database::RAFT_FORMAT,
                })
            );
        }
        assert!(before == fs::read(&path).unwrap());
    }

    let unrelated = directory.path().join("other.db");
    let db = Connection::open(&unrelated).unwrap();
    db.execute("CREATE TABLE unrelated (id INTEGER)", [])
        .unwrap();
    db.pragma_update(None, "user_version", newer).unwrap();
    drop(db);
    assert_eq!(
        SqliteStore::open(&unrelated, OpenOptions::default())
            .await
            .err(),
        Some(OpenError::ForeignDatabase)
    );
}

#[tokio::test]
async fn existing_store_refuses_missing_and_empty_files() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    let identity = store.identity();
    let known = OpenOptions {
        installation_id: Some(identity.installation_id),
        node_id: Some(identity.node_id),
    };
    store.shutdown().await.unwrap();

    fs::remove_file(&path).unwrap();
    assert_eq!(
        SqliteStore::open(&path, known).await.err(),
        Some(OpenError::MissingDatabase)
    );
    assert!(!path.exists());
    fs::File::create(&path).unwrap();
    assert_eq!(
        SqliteStore::open(&path, known).await.err(),
        Some(OpenError::EmptyDatabase)
    );
    assert_eq!(
        SqliteStore::create(&path, known).await.err(),
        Some(OpenError::DatabaseExists)
    );
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    fs::remove_file(&path).unwrap();
    let wal = directory.path().join("store.db-wal");
    fs::write(&wal, b"old sidecar").unwrap();
    assert_eq!(
        SqliteStore::create(&path, known).await.err(),
        Some(OpenError::DatabaseExists)
    );
    assert!(!path.exists());
    assert_eq!(fs::read(wal).unwrap(), b"old sidecar");
}

#[tokio::test]
async fn corrupt_store_refused() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;
    store.shutdown().await.unwrap();

    let db = Connection::open(&path).unwrap();
    let page_size: usize = db
        .pragma_query_value(None, "page_size", |r| r.get::<_, u32>(0))
        .unwrap() as usize;
    let root_page: usize = db
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = 'records'",
            [],
            |r| r.get::<_, u32>(0),
        )
        .unwrap() as usize;
    drop(db);
    let mut bytes = fs::read(&path).unwrap();
    bytes[(root_page - 1) * page_size] = 0;
    fs::write(&path, bytes).unwrap();
    assert_eq!(
        SqliteStore::open(&path, OpenOptions::default()).await.err(),
        Some(OpenError::CorruptDatabase)
    );
}

#[tokio::test]
async fn effective_durability_settings() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    create(&path).await.shutdown().await.unwrap();
    let store = open(&path).await;
    store
        .database
        .run(|handle| {
            let db = &handle.connection;
            let pragma = |name| {
                db.pragma_query_value(None, name, |row| row.get::<_, i32>(0))
                    .unwrap()
            };
            assert_eq!(pragma("synchronous"), 2);
            assert_eq!(pragma("fullfsync"), 1);
            assert_eq!(pragma("checkpoint_fullfsync"), 1);
            assert_eq!(pragma("secure_delete"), 1);
            let mode: String = db
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Point {
    BeforeAppend,
    AfterAppend,
    MidApply,
    AfterApply,
    AfterRenewalCommit,
    BeforeLossMatchCommit,
    AfterLossMatchCommit,
    BeforeLossResolutionCommit,
    AfterLossResolutionCommit,
    BeforeMembershipAppend,
    AfterJointFlush,
    AfterJointCommit,
    BeforeFinalCommit,
    AfterFinalCommit,
    SnapshotBuild,
    SnapshotPublish,
    SnapshotInstall,
    SnapshotInstallStart,
    SnapshotInstalled,
    SnapshotPurge,
}

#[derive(Clone)]
pub(crate) enum Fault {
    Park(Point),
    SnapshotError(Point, Arc<std::sync::atomic::AtomicUsize>),
    Pause {
        point: Point,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<std::sync::Mutex<Option<mpsc::Receiver<()>>>>,
    },
    ScanWal {
        directory: PathBuf,
        needles: Vec<String>,
    },
}

impl Fault {
    pub(crate) fn snapshot(&self, point: Point) -> std::io::Result<()> {
        if let Self::SnapshotError(target, remaining) = self {
            if *target == point
                && remaining
                    .try_update(
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                        |n| n.checked_sub(1),
                    )
                    .is_err()
            {
                return Err(std::io::Error::other("snapshot test interruption"));
            }
        }
        self.reach(point);
        Ok(())
    }

    pub(crate) fn reach(&self, point: Point) {
        match self {
            Self::Park(target) if *target == point => {
                protocol("PARKED");
                loop {
                    thread::park();
                }
            }
            Self::ScanWal { directory, needles } if point == Point::MidApply => {
                scan_credentials(directory, needles, true);
            }
            Self::Pause {
                point: target,
                entered,
                release,
            } if point == *target => {
                let receiver = release.lock().unwrap().take();
                if let Some(receiver) = receiver {
                    entered.notify_one();
                    receiver.recv_timeout(STARTUP_TIMEOUT).unwrap();
                }
            }
            _ => {}
        }
    }
}

fn scan_credentials(directory: &Path, needles: &[String], expect_wal: bool) {
    let mut wal = false;
    let mut shm = false;
    for file in fs::read_dir(directory).unwrap() {
        let path = file.unwrap().path();
        let name = path.as_os_str().to_string_lossy();
        wal |= name.ends_with("-wal");
        shm |= name.ends_with("-shm");
        let bytes = fs::read(&path).unwrap();
        for needle in needles {
            assert!(
                !contains_bytes(&bytes, needle),
                "unexpected bytes in a SQLite artifact"
            );
        }
    }
    assert!(
        !expect_wal || (wal && shm),
        "WAL artifacts were not inspected"
    );
}

fn checkpoint(db: &Connection) {
    let busy: i32 = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy, 0, "test checkpoint did not complete");
}
fn contains_bytes(bytes: &[u8], needle: &str) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[tokio::test]
async fn no_plaintext_credentials() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    let kind = CredentialKind::Setup;
    let setup_token = format!("{}{TENANT_TOKEN_BODY}", kind.prefix());
    let owner_setup = kind.verifier(&setup_token).unwrap();
    let needles = vec![
        PASSWORD.to_owned(),
        token(kind),
        setup_token,
        token(CredentialKind::Session),
        token(CredentialKind::ProjectKey),
    ];
    bootstrap(&store).await;
    let organisation_id = Uuid::from_u128(55);
    let project = ProjectScope {
        organisation_id,
        project_id: Uuid::from_u128(56),
    };
    let grant = SetupGrant {
        id: Uuid::from_u128(57),
        verifier: owner_setup,
        expires_at: AT + 100,
    };

    let result = store
        .propose(command(
            operator(),
            1,
            None,
            Mutation::CreateOrganisation {
                organisation_id,
                name: "Test organisation".into(),
                first_owner_id: Uuid::from_u128(58),
                setup: Some(grant),
            },
        ))
        .await;
    assert!(matches!(
        result,
        Ok(Outcome::V1(Applied::Resource(Resource::Organisation(_))))
    ));

    redeem(&store, owner_setup).await;
    let tenant_session = CredentialKind::Session
        .verifier(&format!(
            "{}{TENANT_TOKEN_BODY}",
            CredentialKind::Session.prefix()
        ))
        .unwrap();
    sign_in(&store, owner_setup.setup_account_id(), tenant_session).await;
    let owner = Actor::Session(tenant_session);
    let result = store
        .propose(command(
            owner,
            1,
            None,
            Mutation::CreateProject {
                project,
                name: "Test project".into(),
                first_owner_id: Uuid::from_u128(59),
            },
        ))
        .await;
    assert!(matches!(
        result,
        Ok(Outcome::V1(Applied::Resource(Resource::Project(_))))
    ));
    let mut needles = needles;
    needles.push(format!(
        "{}{TENANT_TOKEN_BODY}",
        CredentialKind::Session.prefix()
    ));
    let fault = Fault::ScanWal {
        directory: directory.path().into(),
        needles: needles.clone(),
    };
    store
        .database
        .run(move |handle| {
            handle.fault = Some(fault);
            Ok(())
        })
        .await
        .unwrap();
    let result = store
        .propose(command(
            owner,
            2,
            None,
            Mutation::CreateProjectKey {
                project,
                key_id: Uuid::from_u128(60),
                name: "Test key".into(),
                actions: vec![KeyAction::ProjectRead],
                verifier: verifier(CredentialKind::ProjectKey),
            },
        ))
        .await;
    assert!(matches!(
        result,
        Ok(Outcome::V1(Applied::Resource(Resource::ProjectKey(_))))
    ));
    scan_credentials(directory.path(), &needles, false);

    // The full encoded keys and state rows identify SQLite content distinct
    // from the verifiers and command fields retained in the Raft log.
    let pruned_keys = [
        RecordKey::Setup(owner_setup),
        RecordKey::Session(tenant_session),
        RecordKey::Receipt(ReceiptKey {
            principal: ReceiptPrincipal::Account(owner_setup.setup_account_id()),
            method: "PUT".into(),
            path: format!(
                "/organisations/{organisation_id}/projects/{}",
                project.project_id
            ),
            operation_id: Uuid::from_u128(1),
        }),
    ];
    let lookup_keys = pruned_keys.clone();
    let deleted_bytes = store
        .database
        .run(move |handle| {
            checkpoint(&handle.connection);
            let rows = Rows::new(&handle.connection, None);
            let mut encoded = Vec::new();
            for key in lookup_keys {
                let record = rows.get(&key)?.expect("row must exist before pruning");
                encoded.push(serde_json::to_string(&key).unwrap());
                encoded.push(serde_json::to_string(&record).unwrap());
            }
            Ok(encoded)
        })
        .await
        .unwrap();
    let bytes = fs::read(&path).unwrap();
    assert!(deleted_bytes
        .iter()
        .all(|encoded| contains_bytes(&bytes, encoded)));

    seed_clock(&store, AT + RECEIPT_REPLAY_WINDOW + 9).await;
    for key in &pruned_keys {
        let key = key.clone();
        assert!(store
            .database
            .run(move |handle| Ok(Rows::new(&handle.connection, None).get(&key)?.is_some()))
            .await
            .unwrap());
    }
    seed_clock(&store, AT + RECEIPT_REPLAY_WINDOW + 10).await;
    store
        .database
        .run(move |handle| {
            let rows = Rows::new(&handle.connection, None);
            for key in pruned_keys {
                assert!(rows.get(&key)?.is_none(), "pruned key still has a row");
            }
            checkpoint(&handle.connection);
            Ok(())
        })
        .await
        .unwrap();
    needles.extend(deleted_bytes);
    scan_credentials(directory.path(), &needles, false);
    store.shutdown().await.unwrap();
    scan_credentials(directory.path(), &needles, false);
}

fn receipt_key(seq: u64) -> RecordKey {
    RecordKey::Receipt(ReceiptKey {
        principal: ReceiptPrincipal::Account(operator_id()),
        method: "PATCH".into(),
        path: "/installation".into(),
        operation_id: Uuid::from_u128(u128::from(seq)),
    })
}

fn assert_durable_prefix(db: &Connection, count: u64) {
    let rows = Rows::new(db, None);
    let Some(Record::Resource(Resource::Installation(value))) = rows
        .get(&RecordKey::Subject(Subject::Installation))
        .unwrap()
    else {
        panic!("installation row missing");
    };
    assert_eq!(value.version, count + 1);
    assert_eq!(
        rows.change_bounds().unwrap(),
        (Cursor(0), Cursor(count + 2))
    );
    let changes = rows
        .change_rows(Cursor(2), (count + 1).try_into().unwrap())
        .unwrap();
    assert_eq!(changes.len() as u64, count);
    for (index, change) in changes.into_iter().enumerate() {
        let seq = index as u64 + 1;
        let Some(Record::Receipt { outcome, .. }) = rows.get(&receipt_key(seq)).unwrap() else {
            panic!("missing operation receipt");
        };
        let resource = installed(outcome);
        assert_eq!(resource.name, edit_name(seq));
        assert_eq!(resource.version, seq + 1);
        assert_eq!(change.cursor, Cursor(seq + 2));
        assert_eq!(change.subject, Subject::Installation);
        assert_eq!(
            change.change,
            canaveral_domain::Change::Upsert {
                resource: Resource::Installation(resource)
            }
        );
    }
    assert_eq!(rows.get(&receipt_key(count + 1)).unwrap(), None);
}

#[tokio::test]
async fn apply_is_atomic_on_error() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;
    let rejected = command(
        operator(),
        9,
        Some(9),
        Mutation::EditInstallation {
            name: "Rejected edit".into(),
        },
    );
    let before = store.health().await.unwrap().last_applied.unwrap();
    assert_eq!(
        store.propose(rejected).await.unwrap(),
        Applied::Rejected(ErrorCode::VersionConflict).into()
    );
    let position = store.health().await.unwrap().last_applied.unwrap();
    assert_eq!(position, before + 1);
    store
        .database
        .run(|handle| {
            assert_durable_prefix(&handle.connection, 0);
            // Fail after domain writes, including the receipt and changes, while
            // the transaction tries to advance its durable apply checkpoint.
            handle
                .connection
                .execute_batch(
                    "CREATE TEMP TRIGGER fail_apply BEFORE UPDATE ON raft_state
             WHEN new.key = 'applied' BEGIN SELECT RAISE(ABORT, 'test injection'); END;",
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(STARTUP_TIMEOUT, store.propose(edit(1)))
            .await
            .unwrap(),
        Err(StoreError::Unavailable)
    );
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while store.health().await.unwrap().raft_running {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    store
        .database
        .run(move |handle| {
            assert_durable_prefix(&handle.connection, 0);
            assert_eq!(
                crate::raft::last_applied(&handle.connection)?
                    .unwrap()
                    .index,
                position
            );
            Ok(())
        })
        .await
        .unwrap();
    // OpenRaft stops the core after a state machine error. Closing the store
    // releases the connection so a restart can recover the durable log tail.
    let _ = store.shutdown().await;
    let reopened = open(&path).await;
    assert_eq!(
        installed(reopened.propose(edit(1)).await.unwrap()).version,
        2
    );
    reopened
        .database
        .run(|handle| {
            assert_durable_prefix(&handle.connection, 1);
            Ok(())
        })
        .await
        .unwrap();
    reopened.shutdown().await.unwrap();
}

fn protocol(message: &str) {
    println!("STORE_CHILD {message}");
    std::io::stdout().flush().unwrap();
}

#[tokio::test]
async fn crash_child() {
    let Some(path) = std::env::var_os("CANAVERAL_CRASH_DB") else {
        return;
    };
    let store = open(Path::new(&path)).await;
    for seq in 1..=FIRST_ACKS {
        assert_eq!(
            installed(store.propose(edit(seq)).await.unwrap()).version,
            seq + 1
        );
        protocol(&format!("ACK {seq}"));
    }
    let point = match std::env::var("CANAVERAL_CRASH_POINT").unwrap().as_str() {
        "before_append" => Some(Point::BeforeAppend),
        "after_append" => Some(Point::AfterAppend),
        "mid_apply" => Some(Point::MidApply),
        "after_apply" => Some(Point::AfterApply),
        "random" => None,
        _ => panic!("unknown crash point"),
    };
    store
        .database
        .run(move |handle| {
            handle.fault = point.map(Fault::Park);
            Ok(())
        })
        .await
        .unwrap();
    protocol("GO");
    for seq in FIRST_ACKS + 1..u64::from(RECEIPT_QUOTA) {
        assert_eq!(
            installed(store.propose(edit(seq)).await.unwrap()).version,
            seq + 1
        );
        protocol(&format!("ACK {seq}"));
    }
    std::future::pending::<()>().await;
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn kill_child(path: &Path, case: &str, jitter: Duration) -> u64 {
    let snapshot_case = case.starts_with("snapshot_");
    let child_test = if snapshot_case {
        "tests::snapshot_crash_child"
    } else {
        "tests::crash_child"
    };
    let mut child = ChildGuard(
        Process::new(std::env::current_exe().unwrap())
            .args(["--exact", child_test, "--nocapture"])
            .env("CANAVERAL_CRASH_DB", path)
            .env("CANAVERAL_CRASH_POINT", case)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if let Some((_, message)) = line.split_once("STORE_CHILD ") {
                if tx.send(message.to_owned()).is_err() {
                    break;
                }
            }
        }
    });
    let mut acked = 0;
    loop {
        let message = rx
            .recv_timeout(STARTUP_TIMEOUT)
            .expect("crash child did not reach its target");
        if let Some(seq) = message.strip_prefix("ACK ") {
            assert_eq!(seq.parse::<u64>().unwrap(), acked + 1);
            acked += 1;
        }
        if case == "random" && message == "GO" {
            thread::sleep(jitter);
            break;
        }
        if message == "PARKED" {
            assert_eq!(acked, if snapshot_case { 0 } else { FIRST_ACKS });
            break;
        }
    }
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    reader.join().unwrap();
    for message in rx {
        let seq = message
            .strip_prefix("ACK ")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(seq, acked + 1);
        acked += 1;
    }
    acked
}

#[tokio::test]
async fn kill_after_ack() {
    for case in ["before_append", "after_append", "mid_apply", "after_apply"] {
        verify_crash_recovery(case, Duration::ZERO).await;
    }
    crash_windows(4).await;
}

#[tokio::test]
#[ignore = "extended seeded crash-window soak"]
async fn seeded_crash_soak() {
    crash_windows(32).await;
}

async fn crash_windows(trials: usize) {
    let seed: u64 = std::env::var("CANAVERAL_TEST_SEED")
        .map_or(Ok(1729), |value| value.parse())
        .expect("CANAVERAL_TEST_SEED must be a u64");
    println!("Crash-window seed: {seed}");
    let mut random = seed;
    for trial in 0..trials {
        // Fixed LCG for a reproducible sequence of delays after the child's
        // GO event. The OS still determines the exact instruction interrupted.
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let jitter = Duration::from_micros((random >> 32) % 35_000);
        println!("Crash-window trial {trial}: {jitter:?}");
        verify_crash_recovery("random", jitter).await;
    }
}

async fn verify_crash_recovery(case: &str, jitter: Duration) {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;
    store.shutdown().await.unwrap();

    let acked = kill_child(&path, case, jitter);
    // Inspect SQLite before Raft gets a chance to finish replaying the
    // tail. The next edit must have left either all of its rows or none.
    let db = Connection::open(&path).unwrap();
    let latest = Rows::new(&db, None).change_bounds().unwrap().1 .0;
    let applied = latest - 2;
    let checkpoint = crate::raft::last_applied(&db).unwrap().unwrap().index;
    let tail: i64 = db
        .query_row("SELECT max(position) FROM raft_log", [], |row| row.get(0))
        .unwrap();
    let pending = u64::try_from(tail).unwrap() - checkpoint;
    assert!((acked..=acked + 1).contains(&applied), "case {case}");
    match case {
        "before_append" => assert_eq!((applied, pending), (acked, 0)),
        "after_append" | "mid_apply" => assert_eq!((applied, pending), (acked, 1)),
        "after_apply" => assert_eq!((applied, pending), (acked + 1, 0)),
        _ => assert!(applied + pending <= acked + 1),
    }
    assert_durable_prefix(&db, applied);
    drop(db);

    let recovered = open(&path).await;
    recovered
        .database
        .run(move |handle| {
            assert_durable_prefix(&handle.connection, applied + pending);
            Ok(())
        })
        .await
        .unwrap();
    for seq in 1..=acked + 1 {
        let outcome = recovered.propose(edit(seq)).await.unwrap();
        let value = installed(outcome);
        assert_eq!(value.version, seq + 1);
        assert_eq!(value.name, edit_name(seq));
    }
    recovered
        .database
        .run(move |handle| {
            assert_durable_prefix(&handle.connection, acked + 1);
            Ok(())
        })
        .await
        .unwrap();
    recovered.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "local durable write measurement"]
async fn measure_durable_proposals() {
    // Independent writes all succeed regardless of Raft ordering, and the
    // workload stays below the operator's receipt quota.
    const COMMANDS: u64 = 192;
    for concurrency in [1, 8, 32] {
        let directory = tempdir().unwrap();
        let store = create(&directory.path().join("store.db")).await;
        bootstrap(&store).await;
        let proposals = stream::iter(1..=COMMANDS)
            .map(|seq| {
                let organisation_id = Uuid::from_u128(seq.into());
                store.propose(command(
                    operator(),
                    seq,
                    None,
                    Mutation::CreateOrganisation {
                        organisation_id,
                        name: "Benchmark organisation".into(),
                        first_owner_id: Uuid::from_u128(1),
                        setup: None,
                    },
                ))
            })
            .buffer_unordered(concurrency);
        let start = Instant::now();
        proposals
            .for_each(|outcome| async move {
                assert!(matches!(
                    outcome,
                    Ok(Outcome::V1(Applied::Resource(Resource::Organisation(_))))
                ));
            })
            .await;
        let elapsed = start.elapsed().as_secs_f64();
        println!(
            "{concurrency} proposers: {COMMANDS} acknowledged in {elapsed:.3}s, {:.1} proposals/s",
            COMMANDS as f64 / elapsed,
        );
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "local open-time integrity measurement"]
async fn measure_quick_check() {
    const COMMANDS: u64 = 10_000;
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;
    let View::Resource(Resource::Node(node)) = store
        .read(Query {
            actor: Actor::Internal,
            at: AT,
            kind: QueryKind::LocalNode {
                node_id: store.identity().node_id,
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("initialise did not create the local node");
    };
    for seq in 1..=COMMANDS {
        let outcome = store
            .propose(command(
                Actor::Node(canaveral_domain::NodeActor {
                    node_id: node.id,
                    incarnation: node.cluster.incarnation,
                }),
                seq,
                None,
                Mutation::ReportInventory {
                    node_id: node.id,
                    incarnation: node.cluster.incarnation,
                    inventory: NodeInventory {
                        reported_at: AT + seq,
                        ..node.inventory.clone()
                    },
                },
            ))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            Outcome::V1(Applied::Resource(Resource::Node(_)))
        ));
    }
    store.shutdown().await.unwrap();

    let db =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let _: u32 = db
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .unwrap();
    let start = Instant::now();
    database::quick_check(&db).unwrap();
    println!(
        "quick_check after {COMMANDS} inventory reports: {:.3}ms, {} bytes on disk",
        start.elapsed().as_secs_f64() * 1_000.0,
        fs::metadata(&path).unwrap().len(),
    );
}

pub(super) async fn seed_ephemeral_queue(
    store: &SqliteStore,
) -> (
    canaveral_domain::NodeActor,
    ProjectScope,
    Uuid,
    canaveral_domain::EphemeralSpec,
) {
    use canaveral_domain::{
        EphemeralKind, EphemeralSpec, ImageSource, NodeActor, NodeBudgets, Resources, WorkloadKind,
    };
    let node = NodeActor {
        node_id: store.identity().node_id,
        incarnation: 1,
    };
    let project = ProjectScope {
        organisation_id: Uuid::from_u128(101),
        project_id: Uuid::from_u128(102),
    };
    let request_id = Uuid::from_u128(103);
    let cpu = Resources {
        cpu_millicores: 100,
        ..Resources::default()
    };
    let spec = EphemeralSpec {
        kind: EphemeralKind::LinuxSandbox,
        image: "fixture:1".into(),
        image_source: ImageSource::Installation,
        architecture: "aarch64".into(),
        workload_kind: WorkloadKind::General,
        resources: cpu,
        duration_seconds: 10,
        access: Default::default(),
        priority: 1,
        preemptible: true,
        queue_deadline: AT + 50,
    };
    let setup = [
        (
            Some(1),
            Mutation::ConfigureNode {
                node,
                name: None,
                roles: None,
                tenancy: None,
                budgets: Some(NodeBudgets {
                    ephemeral: cpu,
                    ..NodeBudgets::default()
                }),
            },
        ),
        (
            None,
            Mutation::CreateOrganisation {
                organisation_id: project.organisation_id,
                name: "Fixture organisation".into(),
                first_owner_id: Uuid::from_u128(105),
                setup: None,
            },
        ),
        (
            None,
            Mutation::CreateProject {
                project,
                name: "Fixture project".into(),
                first_owner_id: Uuid::from_u128(106),
            },
        ),
        (
            None,
            Mutation::SubmitEphemeral {
                project,
                request_id,
                spec: spec.clone(),
            },
        ),
    ];
    for (i, (version, mutation)) in setup.into_iter().enumerate() {
        let outcome = store
            .propose(command(operator(), i as u64 + 10, version, mutation))
            .await
            .unwrap();
        assert!(
            matches!(outcome, Outcome::V1(Applied::Resource(_))),
            "{outcome:?}"
        );
    }
    (node, project, request_id, spec)
}

#[tokio::test]
async fn ephemeral_queue_and_lease_survive_sqlite_restart() {
    use canaveral_domain::{Collection, EphemeralState, Object};

    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;
    let (node, project, request_id, _) = seed_ephemeral_queue(&store).await;
    let lease_id = Uuid::from_u128(104);
    store.shutdown().await.unwrap();

    let store = SqliteStore::open(&path, OpenOptions::default())
        .await
        .unwrap();
    let View::EphemeralAdmission(Some(expected)) = store
        .read(Query {
            actor: Actor::Node(node),
            at: AT,
            kind: QueryKind::PlanEphemeralAdmission,
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("waiting request was not restored")
    };
    assert_eq!(
        (expected.project, expected.request_id),
        (project, request_id)
    );
    let admit = command(
        Actor::Node(node),
        20,
        None,
        Mutation::AdmitEphemeral { expected, lease_id },
    );
    let outcome = store.propose(admit.clone()).await.unwrap();
    assert!(
        matches!(outcome, Outcome::V1(Applied::Resource(Resource::Ephemeral(ref value)))
        if value.state == EphemeralState::Admitted && value.lease.is_some_and(|lease| lease.id == lease_id))
    );
    store.shutdown().await.unwrap();

    let store = SqliteStore::open(&path, OpenOptions::default())
        .await
        .unwrap();
    assert_eq!(store.propose(admit).await.unwrap(), outcome);
    for (actor, mutation) in [
        (
            operator(),
            Mutation::ReleaseEphemeral {
                project,
                request_id,
                generation: expected.generation,
            },
        ),
        (
            Actor::Node(node),
            Mutation::DestroyEphemeral {
                project,
                request_id,
                generation: expected.generation,
                lease_id,
            },
        ),
    ] {
        let outcome = store
            .propose(command(actor, 30, None, mutation))
            .await
            .unwrap();
        assert!(
            // Destroy is terminal, so it replies with the version it wrote.
            matches!(
                outcome,
                Outcome::V1(Applied::Resource(Resource::Ephemeral(_)) | Applied::Recorded { .. })
            ),
            "{outcome:?}"
        );
    }
    let View::Resource(Resource::Ephemeral(request)) = store
        .read(Query {
            actor: operator(),
            at: AT,
            kind: QueryKind::Get(Subject::Object(Object {
                collection: Collection::Ephemeral { project },
                id: request_id,
            })),
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing request")
    };
    assert_eq!(request.state, EphemeralState::Destroyed);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn empty_member_startup_and_identity() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.db");
    let id = StoreMarker {
        installation_id: Uuid::new_v4(),
        node_id: Uuid::new_v4(),
        epoch: 7,
    };
    fs::write(dir.path().join("unrelated"), b"occupied").unwrap();
    assert_eq!(
        SqliteStore::create(&path, OpenOptions::default())
            .await
            .err(),
        Some(OpenError::NonEmptyDirectory)
    );
    assert_eq!(
        SqliteStore::create_empty_member(&path, id).await.err(),
        Some(OpenError::NonEmptyDirectory)
    );
    fs::remove_file(dir.path().join("unrelated")).unwrap();
    let mut store = SqliteStore::create_empty_member(&path, id).await.unwrap();
    for _ in 0..3 {
        assert_eq!(store.marker(), id);
        assert!(store.health().await.unwrap().raft_running);
        assert_eq!(store.health().await.unwrap().last_applied, None);
        assert!(!store.raft.is_initialized().await.unwrap());
        store.database.run(|handle| {
            let count: i64 = handle.connection.query_row(
                "SELECT (SELECT count(*) FROM raft_log) + (SELECT count(*) FROM raft_state) + (SELECT count(*) FROM records)",
                [], |row| row.get(0),
            ).unwrap();
            assert_eq!(count, 0);
            Ok(())
        }).await.unwrap();
        store.shutdown().await.unwrap();
        store = SqliteStore::open(&path, id).await.unwrap();
    }
    store.shutdown().await.unwrap();

    let wrong = StoreMarker { epoch: 8, ..id };
    assert_eq!(
        SqliteStore::open(&path, wrong).await.err(),
        Some(OpenError::ForeignEpoch {
            expected: 8,
            found: 7
        })
    );
    let wrong = StoreMarker {
        node_id: Uuid::new_v4(),
        ..id
    };
    assert_eq!(
        SqliteStore::open(&path, wrong).await.err(),
        Some(OpenError::ForeignNode {
            expected: wrong.node_id,
            found: id.node_id
        })
    );
    assert_eq!(
        SqliteStore::create_empty_member(&path, id).await.err(),
        Some(OpenError::DatabaseExists)
    );
    assert_eq!(
        SqliteStore::create(&path, OpenOptions::default())
            .await
            .err(),
        Some(OpenError::DatabaseExists)
    );
}

pub(super) fn copy_snapshot(file: &mut fs::File) -> fs::File {
    use std::io::Seek;
    file.rewind().unwrap();
    let mut copy = tempfile::tempfile().unwrap();
    std::io::copy(file, &mut copy).unwrap();
    copy.rewind().unwrap();
    copy
}

pub(super) fn assert_same_snapshot(left: &mut fs::File, right: &mut fs::File) {
    use std::io::{Read, Seek};
    left.rewind().unwrap();
    right.rewind().unwrap();
    let length = left.metadata().unwrap().len();
    assert_eq!(length, right.metadata().unwrap().len());
    let mut a = [0; 65536];
    let mut b = [0; 65536];
    let mut remaining = length;
    while remaining != 0 {
        let n = remaining.min(a.len() as u64) as usize;
        left.read_exact(&mut a[..n]).unwrap();
        right.read_exact(&mut b[..n]).unwrap();
        assert!(a[..n] == b[..n], "snapshot bytes differ");
        remaining -= n as u64;
    }
}

#[tokio::test]
async fn snapshots_round_trip_conformance() {
    let directory = tempdir().unwrap();
    let id = Uuid::from_u128(1);
    let source = SqliteStore::create(
        directory.path().join("store.db"),
        StartupOptions {
            identity: OpenOptions {
                installation_id: Some(id),
                node_id: Some(id),
            },
            compaction: CompactionOptions {
                entries: Some(1_024),
                bytes: None,
                retained_entries: 16,
            },
        },
    )
    .await
    .unwrap();
    store_conformance_at_with_clock(&source, AT, seed_clock).await;
    await_purge(&source, None).await;
    assert_watch_retention(&source).await;
    let receiver_dir = tempdir().unwrap();
    let marker = StoreMarker {
        node_id: Uuid::new_v4(),
        ..source.marker()
    };
    source
        .raft
        .add_learner(
            marker.node_id,
            crate::raft::Member::new(marker.node_id),
            false,
        )
        .await
        .unwrap();
    let mut snapshot = snapshot::build(&source.database).await.unwrap();
    let receiver = SqliteStore::create_empty_member(receiver_dir.path().join("store.db"), marker)
        .await
        .unwrap();
    snapshot::install(
        &receiver.database,
        snapshot.meta.clone(),
        copy_snapshot(&mut snapshot.snapshot),
    )
    .await
    .unwrap();
    assert_eq!(receiver.marker(), marker);
    assert_eq!(
        receiver.health().await.unwrap().last_applied,
        source.health().await.unwrap().last_applied
    );
    receiver
        .database
        .run(|handle| {
            let vote: i64 = handle
                .connection
                .query_row(
                    "SELECT count(*) FROM raft_state WHERE key = 'vote'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(vote, 0);
            Ok(())
        })
        .await
        .unwrap();
    let mut rebuilt = snapshot::build(&receiver.database).await.unwrap();
    assert_same_snapshot(&mut snapshot.snapshot, &mut rebuilt.snapshot);
    {
        use std::io::{Read, Seek};
        let length = snapshot.snapshot.metadata().unwrap().len();
        assert!(length > 65_536);
        for boundary in (65_536..length).step_by(65_536) {
            snapshot.snapshot.rewind().unwrap();
            let mut prefix = tempfile::tempfile().unwrap();
            std::io::copy(&mut (&mut *snapshot.snapshot).take(boundary), &mut prefix).unwrap();
            assert!(
                snapshot::install(&receiver.database, snapshot.meta.clone(), prefix)
                    .await
                    .is_err()
            );
        }
    }
    receiver.shutdown().await.unwrap();
    let reopened = SqliteStore::open(receiver_dir.path().join("store.db"), marker)
        .await
        .unwrap();
    assert!(reopened
        .raft
        .with_raft_state(move |state| {
            state
                .membership_state
                .committed()
                .membership()
                .non_write_voter_ids()
                .any(|id| id == marker.node_id)
        })
        .await
        .unwrap());
    let mut stored = snapshot::current(&reopened.database)
        .await
        .unwrap()
        .unwrap();
    assert_same_snapshot(&mut snapshot.snapshot, &mut stored.snapshot);
    reopened.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

async fn assert_watch_retention(store: &SqliteStore) {
    let (account, at, floor) = store
        .database
        .run(|handle| {
            let db = &handle.connection;
            let rows = Rows::new(db, None);
            let Some(Record::Maintenance(maintenance)) = rows.get(&RecordKey::Maintenance)? else {
                panic!("maintenance record missing");
            };
            let mut statement = db.prepare("SELECT data FROM records").unwrap();
            let mut records = statement.query([]).unwrap();
            while let Some(row) = records.next().unwrap() {
                let record = database::decode::<Record>(&row.get::<_, Vec<u8>>(0).unwrap())?;
                if let Record::Resource(Resource::Account(account)) = record {
                    if account.operator {
                        return Ok((account, maintenance.at, rows.change_bounds()?.0));
                    }
                }
            }
            panic!("operator account missing");
        })
        .await
        .unwrap();
    let session = verifier(CredentialKind::Session);
    let Command::V2(mut sign_in) = command(
        Actor::Internal,
        9_000,
        None,
        Mutation::SignIn {
            account_id: account.id,
            checked_version: account.version,
            session_id: Uuid::from_u128(9_000),
            verifier: session,
            expires_at: at + 100,
        },
    );
    sign_in.at = at;
    assert!(matches!(
        store.propose(Command::V2(sign_in)).await,
        Ok(Outcome::V1(Applied::Session(_)))
    ));
    let actor = Actor::Session(session);
    let watch = canaveral_domain::WatchScope::Installation;
    let point = store
        .read(Query {
            actor,
            at,
            kind: QueryKind::WatchCheckpoint(watch),
        })
        .await
        .unwrap()
        .unwrap();
    let View::WatchCheckpoint(grant) = point.value else {
        panic!("watch checkpoint missing");
    };
    let scope = Scope {
        actor,
        at,
        watch,
        grant,
        limit: 1,
    };
    assert!(floor > Cursor(0));
    assert_eq!(
        store.changes(scope, Cursor(0)).await,
        Ok(Err(ErrorCode::CursorExpired))
    );
    assert_eq!(
        store.changes(scope, floor).await.unwrap().unwrap().records[0].cursor,
        Cursor(floor.0 + 1)
    );
}

#[tokio::test]
async fn rejects_invalid_snapshots_without_replacing_state() {
    use std::io::{Seek, SeekFrom};
    let dir = tempdir().unwrap();
    let source = create(&dir.path().join("store.db")).await;
    bootstrap(&source).await;
    let mut initial = snapshot::build(&source.database).await.unwrap();
    source.propose(edit(1)).await.unwrap();
    let before = read_installation(&source).await;

    let old = copy_snapshot(&mut initial.snapshot);
    assert!(
        snapshot::install(&source.database, initial.meta.clone(), old)
            .await
            .is_err()
    );
    let mut fresh = snapshot::build(&source.database).await.unwrap();
    let truncated = copy_snapshot(&mut fresh.snapshot);
    truncated
        .set_len(truncated.metadata().unwrap().len() - 1)
        .unwrap();
    let mut corrupt = copy_snapshot(&mut fresh.snapshot);
    corrupt.seek(SeekFrom::End(-1)).unwrap();
    use std::io::Read;
    let mut last = [0];
    corrupt.read_exact(&mut last).unwrap();
    corrupt.seek(SeekFrom::End(-1)).unwrap();
    corrupt.write_all(&[last[0] ^ 1]).unwrap();
    let oversized = tempfile::tempfile().unwrap();
    oversized.set_len(snapshot::MAX_BYTES + 1).unwrap();
    for file in [truncated, corrupt, oversized] {
        assert!(
            snapshot::install(&source.database, fresh.meta.clone(), file)
                .await
                .is_err()
        );
        assert_eq!(read_installation(&source).await, before);
    }
    for marker in [
        StoreMarker {
            epoch: 2,
            ..source.marker()
        },
        StoreMarker {
            installation_id: Uuid::new_v4(),
            ..source.marker()
        },
    ] {
        let target = tempdir().unwrap();
        let receiver = SqliteStore::create_empty_member(target.path().join("store.db"), marker)
            .await
            .unwrap();
        assert!(snapshot::install(
            &receiver.database,
            fresh.meta.clone(),
            copy_snapshot(&mut fresh.snapshot)
        )
        .await
        .is_err());
        assert_eq!(receiver.health().await.unwrap().last_applied, None);
        assert!(snapshot::current(&receiver.database)
            .await
            .unwrap()
            .is_none());
        receiver.shutdown().await.unwrap();
    }
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_install_checks_the_ordinary_reservation_limit_by_provenance() {
    use canaveral_domain::{
        Bucket, CapacityLedger, HostRole, ReservationRequest, Resources, Transaction, WorkloadKind,
        MAX_NODE_RESERVATIONS,
    };
    let dir = tempdir().unwrap();
    let source = create(&dir.path().join("store.db")).await;
    bootstrap(&source).await;
    let node_id = source.marker().node_id;
    // `ordinary` permanent reservations, then `claims` failover claims.
    let ledger = |ordinary: usize, claims: usize| {
        let mut ledger = CapacityLedger::default();
        for index in 0..ordinary + claims {
            let workload_id = Uuid::from_u128(index as u128 + 1);
            ledger.reservations.insert(
                workload_id,
                ReservationRequest {
                    workload_id,
                    organisation_id: None,
                    workload_kind: WorkloadKind::General,
                    preemptible: false,
                    bucket: Bucket::Permanent,
                    architecture: "aarch64".into(),
                    role: HostRole::Vm,
                    resources: Resources {
                        cpu_millicores: 1,
                        ..Resources::default()
                    },
                    borrowed: Resources::default(),
                    failover: index >= ordinary,
                },
            );
        }
        ledger
    };
    let write = |ledger: CapacityLedger| {
        source.database.run(move |handle| {
            let tx = handle
                .connection
                .unchecked_transaction()
                .map_err(database::sql_error)?;
            Rows::new(&tx, None).put(
                RecordKey::CapacityLedger(node_id),
                Record::CapacityLedger(ledger),
            )?;
            tx.commit().map_err(database::sql_error)
        })
    };
    let receiver_dir = tempdir().unwrap();
    let receiver = SqliteStore::create_empty_member(
        receiver_dir.path().join("store.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        },
    )
    .await
    .unwrap();

    // Rows written below admission bypass the limit only to build the images.
    let mut relabelled = ledger(MAX_NODE_RESERVATIONS, 0);
    let mut environment = relabelled.reservations.pop_last().unwrap().1;
    environment.bucket = Bucket::Ephemeral;
    environment.failover = true;
    relabelled
        .reservations
        .insert(environment.workload_id, environment);
    for (image, reason) in [
        (
            ledger(MAX_NODE_RESERVATIONS + 1, 0),
            "snapshot ledger exceeds the node reservation limit",
        ),
        // An ordinary reservation marked as a failover claim does not
        // escape the count.
        (relabelled, "snapshot ledger holds an invalid reservation"),
    ] {
        write(image).await.unwrap();
        let mut refused = snapshot::build(&source.database).await.unwrap();
        let error = snapshot::install(
            &receiver.database,
            refused.meta.clone(),
            copy_snapshot(&mut refused.snapshot),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), reason);
        assert_eq!(receiver.health().await.unwrap().last_applied, None);
        assert!(snapshot::current(&receiver.database)
            .await
            .unwrap()
            .is_none());
    }

    // Ordinary reservations at the limit restore with failover claims past
    // it, and provenance survives the restore.
    let accepted = ledger(MAX_NODE_RESERVATIONS, 8);
    write(accepted.clone()).await.unwrap();
    let at_limit = snapshot::build(&source.database).await.unwrap();
    snapshot::install(&receiver.database, at_limit.meta, at_limit.snapshot)
        .await
        .unwrap();
    let restored = receiver
        .database
        .run(move |handle| {
            Rows::new(&handle.connection, None).get(&RecordKey::CapacityLedger(node_id))
        })
        .await
        .unwrap();
    assert_eq!(restored, Some(Record::CapacityLedger(accepted)));
    receiver.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_install_enforces_configured_receive_limits() {
    let source_dir = tempdir().unwrap();
    let source = create(&source_dir.path().join("store.db")).await;
    bootstrap(&source).await;
    let mut image = snapshot::build(&source.database).await.unwrap();
    let size = image.snapshot.metadata().unwrap().len();
    let receiver_dir = tempdir().unwrap();
    let receiver = SqliteStore::create_empty_member(
        receiver_dir.path().join("store.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        },
    )
    .await
    .unwrap();

    for (limits, expected) in [
        (
            SnapshotLimits {
                total_bytes: size - 1,
                ..SnapshotLimits::default()
            },
            "invalid snapshot size",
        ),
        (
            SnapshotLimits {
                total_bytes: size,
                frame_bytes: 1,
            },
            "invalid snapshot frame length",
        ),
    ] {
        receiver.set_snapshot_limits(limits);
        let error = snapshot::install(
            &receiver.database,
            image.meta.clone(),
            copy_snapshot(&mut image.snapshot),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
        let health = receiver.health().await.unwrap();
        assert_eq!(health.last_applied, None);
        assert_eq!(health.snapshot_size_bytes, None);
    }

    receiver.set_snapshot_limits(SnapshotLimits {
        total_bytes: size,
        ..SnapshotLimits::default()
    });
    snapshot::install(&receiver.database, image.meta, image.snapshot)
        .await
        .unwrap();
    let health = receiver.health().await.unwrap();
    assert_eq!(health.snapshot_size_bytes, Some(size));
    assert_eq!(health.snapshot_install_limit_bytes, size);
    assert!(health.snapshot_approaching_limit);
    receiver.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn current_layout_can_snapshot_and_restore() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;
    let marker = store.marker();
    store.shutdown().await.unwrap();

    let reopened = SqliteStore::open(&path, marker).await.unwrap();
    let newer = Connection::open(&path).unwrap();
    let version = newer
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(
        database::require_supported_schema(version, 2)
            .unwrap_err()
            .to_string(),
        "store schema 50 is newer than supported schema 2"
    );
    drop(newer);
    let built = snapshot::build(&reopened.database).await.unwrap();
    let target_dir = tempdir().unwrap();
    let restored = SqliteStore::create_empty_member(
        target_dir.path().join("store.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..marker
        },
    )
    .await
    .unwrap();
    snapshot::install(&restored.database, built.meta, built.snapshot)
        .await
        .unwrap();
    assert_eq!(
        restored.health().await.unwrap().last_applied,
        reopened.health().await.unwrap().last_applied
    );
    restored.shutdown().await.unwrap();
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_install_preserves_renewal_identity_and_retirement() {
    use canaveral_domain::{
        LeaseAdmission, LeasePosition, LeaseRenewal, NodeActor, ProtectedExecution,
        LEASE_DURATION_NS,
    };
    let dir = tempdir().unwrap();
    let source = create(&dir.path().join("source.db")).await;
    let identity = source.identity();
    source.propose(initialise(identity)).await.unwrap();
    let position = LeasePosition {
        term: 1,
        index: 2,
        leader: identity.node_id,
    };
    let build = |mutation| {
        Command::V2(canaveral_domain::CommandV2 {
            actor: Actor::Internal,
            at: AT,
            operation: None,
            if_match: None,
            mutation,
        })
    };
    let mut retries = Vec::new();
    for permit_id in [1, 2] {
        let execution_generation = Uuid::from_u128(10 + u128::from(permit_id));
        let execution = ProtectedExecution {
            installation_id: identity.installation_id,
            workload_id: Uuid::from_u128(8),
            node: NodeActor {
                node_id: identity.node_id,
                incarnation: 1,
            },
            generation: 1,
            execution_generation,
            epoch: 1,
            boot_origin: Uuid::from_u128(9),
            supervisor_origin: 1,
        };
        let admission = LeaseAdmission {
            binding: canaveral_domain::LeaseBinding::Vm,
            execution,
            permit_id,
            admission: position,
            required_revocation: 1,
            roster: position,
            voter_keys_digest: [1; 32],
        };
        let renewal = LeaseRenewal {
            execution,
            permit_id,
            admission: position,
            required_revocation: 1,
            roster: position,
            voter_keys_digest: [1; 32],
            challenge: 1,
            sent_nanos: 100,
            duration_nanos: LEASE_DURATION_NS,
            term_floor: 1,
        };
        assert_eq!(
            source
                .propose(build(Mutation::AdmitProtectedExecution { admission }))
                .await
                .unwrap(),
            Applied::Empty.into()
        );
        let renew = build(Mutation::RenewProtectedExecution {
            renewal,
            committing_term: 1,
        });
        assert_eq!(
            source.propose(renew.clone()).await.unwrap(),
            Applied::Empty.into()
        );
        if permit_id == 2 {
            assert_eq!(
                source
                    .propose(build(Mutation::RetireProtectedExecution {
                        execution_generation
                    }))
                    .await
                    .unwrap(),
                Applied::Empty.into()
            );
        }
        retries.push(renew);
    }

    let image = snapshot::build(&source.database).await.unwrap();
    let restored_dir = tempdir().unwrap();
    let restored = SqliteStore::create_empty_member(
        restored_dir.path().join("restored.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        },
    )
    .await
    .unwrap();
    snapshot::install(&restored.database, image.meta, image.snapshot)
        .await
        .unwrap();
    restored
        .database
        .run(move |handle| {
            let tx = handle
                .connection
                .transaction()
                .map_err(database::sql_error)?;
            let mut rows = Rows::new(&tx, None);
            for (command, code) in retries
                .into_iter()
                .zip([ErrorCode::AlreadyExists, ErrorCode::InvalidRequest])
            {
                assert_eq!(
                    canaveral_domain::apply(&mut rows, command)?,
                    Applied::Rejected(code).into()
                );
            }
            Ok(())
        })
        .await
        .unwrap();
    restored.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_install_interruptions_leave_old_state() {
    let source_dir = tempdir().unwrap();
    let source = create(&source_dir.path().join("store.db")).await;
    bootstrap(&source).await;
    let mut before = snapshot::build(&source.database).await.unwrap();
    source.propose(edit(1)).await.unwrap();
    let mut after = snapshot::build(&source.database).await.unwrap();
    let receiver_dir = tempdir().unwrap();
    let receiver = SqliteStore::create_empty_member(
        receiver_dir.path().join("store.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        },
    )
    .await
    .unwrap();
    snapshot::install(
        &receiver.database,
        before.meta.clone(),
        copy_snapshot(&mut before.snapshot),
    )
    .await
    .unwrap();
    let expected = receiver.health().await.unwrap().last_applied;
    let rows = source
        .database
        .run(|handle| {
            let count = handle
                .connection
                .query_row(
                    "SELECT (SELECT count(*) FROM records) + (SELECT count(*) FROM changes)",
                    [],
                    |row| row.get::<_, u32>(0),
                )
                .unwrap();
            Ok(count as usize)
        })
        .await
        .unwrap();
    let faults = [
        (Point::SnapshotInstallStart, 0),
        (Point::SnapshotPublish, 0),
    ]
    .into_iter()
    .chain((0..rows).map(|row| (Point::SnapshotInstall, row)));
    for (point, skip) in faults {
        receiver
            .database
            .run(move |handle| {
                handle.fault = Some(Fault::SnapshotError(point, Arc::new(skip.into())));
                Ok(())
            })
            .await
            .unwrap();
        let err = snapshot::install(
            &receiver.database,
            after.meta.clone(),
            copy_snapshot(&mut after.snapshot),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "snapshot test interruption");
        assert_eq!(receiver.health().await.unwrap().last_applied, expected);
        let mut current = snapshot::current(&receiver.database)
            .await
            .unwrap()
            .unwrap();
        assert_same_snapshot(&mut before.snapshot, &mut current.snapshot);
        receiver
            .database
            .run(|handle| {
                assert_durable_prefix(&handle.connection, 0);
                Ok(())
            })
            .await
            .unwrap();
    }
    source.shutdown().await.unwrap();
    receiver.shutdown().await.unwrap();
}

async fn purged(store: &SqliteStore) -> Option<crate::raft::LogId> {
    store
        .database
        .run(|handle| database::raft_state(&handle.connection, crate::raft::PURGED))
        .await
        .unwrap()
}

async fn await_purge(store: &SqliteStore, beyond: Option<crate::raft::LogId>) {
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while purged(store).await <= beyond {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn compaction_restarts_and_receipts_survive_restore() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.db");
    let policy = CompactionOptions {
        entries: Some(5),
        bytes: None,
        retained_entries: 2,
    };
    let store = SqliteStore::create(
        &path,
        StartupOptions {
            identity: OpenOptions::default(),
            compaction: policy,
        },
    )
    .await
    .unwrap();
    bootstrap(&store).await;
    let first = store.propose(edit(1)).await.unwrap();
    let mut previous = purged(&store).await;
    for group in 0..3 {
        for seq in 2 + group * 6..8 + group * 6 {
            assert_eq!(
                installed(store.propose(edit(seq)).await.unwrap()).version,
                seq + 1
            );
        }
        await_purge(&store, previous).await;
        previous = purged(&store).await;
        store
            .database
            .run(move |handle| {
                let meta: snapshot::Meta =
                    database::raft_state(&handle.connection, snapshot::SNAPSHOT_META)?.unwrap();
                let last = meta.last_log_id.unwrap().index;
                let retained: i64 = handle
                    .connection
                    .query_row(
                        "SELECT count(*) FROM raft_log WHERE position > ?1 AND position <= ?2",
                        [
                            database::sql_index(last - policy.retained_entries)?,
                            database::sql_index(last)?,
                        ],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(retained, database::sql_index(policy.retained_entries)?);
                Ok(())
            })
            .await
            .unwrap();
    }
    store.shutdown().await.unwrap();

    let store = open(&path).await;
    assert!(purged(&store).await >= previous);
    assert_eq!(
        installed(store.propose(edit(20)).await.unwrap()).version,
        21
    );
    assert_eq!(store.propose(edit(1)).await.unwrap(), first);
    let image = snapshot::build(&store.database).await.unwrap();
    let marker = store.marker();
    let vote = store
        .database
        .run(|handle| {
            database::raft_state::<openraft::type_config::alias::VoteOf<crate::raft::Types>>(
                &handle.connection,
                "vote",
            )
        })
        .await
        .unwrap()
        .unwrap();
    store.shutdown().await.unwrap();

    // A replacement in this fixture uses the same identity only after the
    // old node is offline. The protocol RPC supplies the source leader vote.
    let other = tempdir().unwrap();
    let other_path = other.path().join("store.db");
    let receiver = SqliteStore::create_empty_member(&other_path, marker)
        .await
        .unwrap();
    receiver
        .raft
        .install_full_snapshot(vote, image)
        .await
        .unwrap();
    receiver.shutdown().await.unwrap();
    let restored = SqliteStore::open(&other_path, marker).await.unwrap();
    assert_eq!(restored.propose(edit(1)).await.unwrap(), first);
    assert_eq!(
        installed(restored.propose(edit(21)).await.unwrap()).version,
        22
    );
    restored.shutdown().await.unwrap();
}

#[tokio::test]
async fn byte_trigger_compacts_after_a_failed_probe() {
    use std::sync::atomic::Ordering;
    let dir = tempdir().unwrap();
    let store = SqliteStore::create(
        dir.path().join("store.db"),
        StartupOptions {
            identity: OpenOptions::default(),
            compaction: CompactionOptions {
                entries: None,
                bytes: Some(1_000),
                retained_entries: 0,
            },
        },
    )
    .await
    .unwrap();
    // Hold sampling until the log table is gone. The monitor's first tick
    // lands two seconds after create, and on a slow runner bootstrap and
    // propose can take longer. A probe that succeeds first would trigger a
    // snapshot whose log purge then races the rename below. Nothing has
    // yielded since create returned, so the monitor has not sampled yet.
    store
        .database
        .size_probe_held()
        .store(true, Ordering::Release);
    bootstrap(&store).await;
    store.propose(edit(1)).await.unwrap();
    store
        .database
        .run(|handle| {
            handle
                .connection
                .execute_batch("ALTER TABLE raft_log RENAME TO held_log")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    store
        .database
        .size_probe_held()
        .store(false, Ordering::Release);
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while store.database.size_probe_failures().load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(purged(&store).await.is_none());
    store
        .database
        .run(|handle| {
            handle
                .connection
                .execute_batch("ALTER TABLE held_log RENAME TO raft_log")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    await_purge(&store, None).await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_crash_child() {
    let Some(path) = std::env::var_os("CANAVERAL_CRASH_DB") else {
        return;
    };
    let store = SqliteStore::open(
        Path::new(&path),
        StartupOptions {
            identity: OpenIdentity::InitialEpoch(OpenOptions::default()),
            compaction: CompactionOptions {
                entries: None,
                bytes: None,
                retained_entries: 0,
            },
        },
    )
    .await
    .unwrap();
    let point = match std::env::var("CANAVERAL_CRASH_POINT").unwrap().as_str() {
        "snapshot_build" => Point::SnapshotBuild,
        "snapshot_publish" => Point::SnapshotPublish,
        "snapshot_purge" => Point::SnapshotPurge,
        "snapshot_install_before" => Point::SnapshotPublish,
        "snapshot_install_after" => Point::SnapshotInstalled,
        _ => panic!("unknown snapshot crash point"),
    };
    store
        .database
        .run(move |handle| {
            handle.fault = Some(Fault::Park(point));
            Ok(())
        })
        .await
        .unwrap();
    if std::env::var("CANAVERAL_CRASH_POINT")
        .unwrap()
        .starts_with("snapshot_install_")
    {
        let directory = Path::new(&path).parent().unwrap();
        let meta =
            serde_json::from_slice(&fs::read(directory.join("input.meta")).unwrap()).unwrap();
        let file = fs::File::open(directory.join("input.snapshot")).unwrap();
        snapshot::install(&store.database, meta, file)
            .await
            .unwrap();
    } else {
        store.raft.trigger().snapshot().await.unwrap();
    }
    std::future::pending::<()>().await;
}

#[tokio::test]
async fn kill_during_snapshot_publication_and_purge() {
    for case in ["snapshot_build", "snapshot_publish", "snapshot_purge"] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = create(&path).await;
        bootstrap(&store).await;
        let first = store.propose(edit(1)).await.unwrap();
        store.shutdown().await.unwrap();
        assert_eq!(kill_child(&path, case, Duration::ZERO), 0);
        let reopened = open(&path).await;
        assert!(purged(&reopened).await.is_none());
        let published = snapshot::current(&reopened.database).await.unwrap();
        assert_eq!(published.is_some(), case == "snapshot_purge");
        assert_eq!(reopened.propose(edit(1)).await.unwrap(), first);
        assert_eq!(
            installed(reopened.propose(edit(2)).await.unwrap()).version,
            3
        );
        reopened.shutdown().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "local phase 1 snapshot and compaction measurement"]
async fn measure_snapshot_storage() {
    use canaveral_domain::{
        Collection, Object, Organisation, OrganisationState, OwnerSetup, Transaction,
    };
    let policy = CompactionOptions {
        entries: None,
        bytes: None,
        retained_entries: 8,
    };
    for count in [10_000_u64, 100_000] {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("store.db");
        let store = SqliteStore::create(
            &db_path,
            StartupOptions {
                identity: OpenOptions::default(),
                compaction: policy,
            },
        )
        .await
        .unwrap();
        bootstrap(&store).await;
        store
            .database
            .run(move |handle| {
                let tx = handle.connection.transaction().unwrap();
                let mut rows = Rows::new(&tx, None);
                for seq in 1..=count {
                    let id = Uuid::from_u128(seq.into());
                    rows.put(
                        RecordKey::Subject(Subject::Object(Object {
                            collection: Collection::Organisations,
                            id,
                        })),
                        Record::Resource(Resource::Organisation(Organisation {
                            id,
                            name: format!("Fixture organisation {seq}"),
                            state: OrganisationState::Active,
                            created_at: AT,
                            member_count: 0,
                            project_count: 0,
                            version: 1,
                            owner_setup: OwnerSetup::Complete,
                        })),
                    )?;
                }
                tx.commit().unwrap();
                Ok(())
            })
            .await
            .unwrap();
        let View::Resource(Resource::Node(node)) = store
            .read(Query {
                actor: Actor::Internal,
                at: AT,
                kind: QueryKind::LocalNode {
                    node_id: store.identity().node_id,
                },
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            panic!("missing local node");
        };
        let report = |seq| {
            command(
                Actor::Node(canaveral_domain::NodeActor {
                    node_id: node.id,
                    incarnation: node.cluster.incarnation,
                }),
                seq,
                None,
                Mutation::ReportInventory {
                    node_id: node.id,
                    incarnation: node.cluster.incarnation,
                    inventory: NodeInventory {
                        reported_at: AT + seq,
                        ..node.inventory.clone()
                    },
                },
            )
        };
        let db = store.database.clone();
        let start = Instant::now();
        let build = tokio::spawn(async move {
            let snap = snapshot::build(&db).await.unwrap();
            (snap, start.elapsed())
        });
        let mut writes = Vec::new();
        let mut seq = 1;
        while !build.is_finished() {
            let write_start = Instant::now();
            let result = store.propose(report(seq)).await.unwrap();
            assert!(matches!(
                result,
                Outcome::V1(Applied::Resource(Resource::Node(_)))
            ));
            writes.push(write_start.elapsed());
            seq += 1;
        }
        let (image, build_time) = build.await.unwrap();
        let size = image.snapshot.metadata().unwrap().len();
        let receiver_dir = tempdir().unwrap();
        let receiver = SqliteStore::create_empty_member(
            receiver_dir.path().join("store.db"),
            StoreMarker {
                node_id: Uuid::new_v4(),
                ..store.marker()
            },
        )
        .await
        .unwrap();
        let start = Instant::now();
        snapshot::install(&receiver.database, image.meta, image.snapshot)
            .await
            .unwrap();
        let install = start.elapsed();
        receiver.shutdown().await.unwrap();

        // Observe two successive compacted generations at the same live size.
        let mut prior = purged(&store).await;
        let mut sizes = Vec::new();
        for _ in 0..2 {
            for _ in 0..128 {
                store.propose(report(seq)).await.unwrap();
                seq += 1;
            }
            store.raft.trigger().snapshot().await.unwrap();
            await_purge(&store, prior).await;
            prior = purged(&store).await;
            let db = fs::metadata(&db_path).unwrap().len();
            let wal = fs::metadata(dir.path().join("store.db-wal")).map_or(0, |info| info.len());
            sizes.push((db, wal));
        }
        writes.sort_unstable();
        println!(
            "{count} synthetic organisations plus bootstrap: snapshot {size} bytes, build {:.2}ms, install {:.2}ms; concurrent n={}, p50 {:.2}ms, max {:.2}ms; two compacted (database, WAL) lengths {sizes:?}",
            build_time.as_secs_f64() * 1_000.0, install.as_secs_f64() * 1_000.0, writes.len(),
            writes[writes.len() / 2].as_secs_f64() * 1_000.0, writes.last().unwrap().as_secs_f64() * 1_000.0,
        );
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn create_resumes_only_pending_bootstrap() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("store.db");
    let options = OpenOptions {
        installation_id: Some(Uuid::new_v4()),
        node_id: Some(Uuid::new_v4()),
    };
    let pending = Database::open(path.clone(), OpenMode::Bootstrap(options), false).unwrap();
    let marker = pending.marker();
    pending.close().await.unwrap();

    assert_eq!(
        SqliteStore::open(&path, marker).await.err(),
        Some(OpenError::BootstrapPending)
    );
    let wrong = OpenOptions {
        node_id: Some(Uuid::new_v4()),
        ..options
    };
    assert!(matches!(
        SqliteStore::create(&path, wrong).await.err(),
        Some(OpenError::ForeignNode { .. })
    ));
    let wrong = OpenOptions {
        installation_id: Some(Uuid::new_v4()),
        ..options
    };
    assert!(matches!(
        SqliteStore::create(&path, wrong).await.err(),
        Some(OpenError::ForeignInstallation { .. })
    ));
    let resumed = SqliteStore::create(&path, OpenOptions::default())
        .await
        .unwrap();
    assert_eq!(resumed.marker(), marker);
    assert!(resumed.health().await.unwrap().last_applied.is_some());
    resumed.shutdown().await.unwrap();
    assert_eq!(
        SqliteStore::create(&path, options).await.err(),
        Some(OpenError::DatabaseExists)
    );
    SqliteStore::open(&path, marker)
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();

    // Reproduce a second interruption after the first membership was flushed
    // to the log but before it applied and cleared the flag.
    let original = Connection::open(&path).unwrap();
    let membership: Vec<u8> = original
        .query_row("SELECT entry FROM raft_log WHERE position = 0", [], |row| {
            row.get(0)
        })
        .unwrap();
    drop(original);
    let interrupted = tempdir().unwrap();
    let path = interrupted.path().join("store.db");
    let pending = Database::open(path.clone(), OpenMode::Bootstrap(options), false).unwrap();
    pending
        .run(move |handle| {
            handle
                .connection
                .execute("INSERT INTO raft_log VALUES (0, ?1)", [membership])
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    pending.close().await.unwrap();
    assert_eq!(
        SqliteStore::open(&path, marker).await.err(),
        Some(OpenError::BootstrapPending)
    );
    let resumed = SqliteStore::create(&path, options).await.unwrap();
    assert_eq!(resumed.marker(), marker);
    resumed.shutdown().await.unwrap();
    SqliteStore::open(&path, marker)
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn optional_snapshot_build_error_retries_without_stopping_raft() {
    let dir = tempdir().unwrap();
    let store = create(&dir.path().join("store.db")).await;
    bootstrap(&store).await;
    store
        .database
        .run(|handle| {
            handle.fault = Some(Fault::SnapshotError(
                Point::SnapshotBuild,
                Arc::new(0.into()),
            ));
            Ok(())
        })
        .await
        .unwrap();
    store.raft.trigger().snapshot().await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !store.database.snapshot_build().in_backoff() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let health = store.health().await.unwrap();
    assert!(health.raft_running);
    assert_eq!(health.snapshot_build_failures, 1);
    assert_eq!(health.snapshot_last_index, None);
    assert!(snapshot::current(&store.database).await.unwrap().is_none());
    store.propose(edit(1)).await.unwrap();
    store
        .database
        .run(|handle| {
            handle.fault = None;
            Ok(())
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let health = store.health().await.unwrap();
            if health.snapshot_last_index.is_some() && health.snapshot_build_failures == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(store.health().await.unwrap().raft_running);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn log_byte_probe_does_not_take_writer() {
    let dir = tempdir().unwrap();
    let store = create(&dir.path().join("store.db")).await;
    let (held, entered) = tokio::sync::oneshot::channel();
    let (release, unlocked) = mpsc::channel();
    let db = store.database.clone();
    let writer = tokio::spawn(async move {
        db.run(move |_| {
            held.send(()).unwrap();
            unlocked.recv_timeout(STARTUP_TIMEOUT).unwrap();
            Ok(())
        })
        .await
        .unwrap();
    });
    entered.await.unwrap();
    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        store.database.unsnapshotted_log_bytes(),
    )
    .await;
    release.send(()).unwrap();
    writer.await.unwrap();
    assert!(bytes.unwrap().unwrap() > 0);
    store.shutdown().await.unwrap();
}

async fn pause_snapshot_build(store: &SqliteStore) -> (Arc<tokio::sync::Notify>, mpsc::Sender<()>) {
    let entered = Arc::new(tokio::sync::Notify::new());
    let (release, receiver) = mpsc::channel();
    let fault = Fault::Pause {
        point: Point::SnapshotBuild,
        entered: entered.clone(),
        release: Arc::new(std::sync::Mutex::new(Some(receiver))),
    };
    store
        .database
        .run(move |handle| {
            handle.fault = Some(fault);
            Ok(())
        })
        .await
        .unwrap();
    (entered, release)
}

#[tokio::test]
async fn snapshot_build_keeps_its_view_while_writes_continue() {
    let dir = tempdir().unwrap();
    let store = create(&dir.path().join("store.db")).await;
    bootstrap(&store).await;
    let mut before = snapshot::build(&store.database).await.unwrap();
    let (entered, release) = pause_snapshot_build(&store).await;
    let db = store.database.clone();
    let builder = tokio::spawn(async move { snapshot::build(&db).await });
    tokio::time::timeout(STARTUP_TIMEOUT, entered.notified())
        .await
        .unwrap();
    let result = tokio::time::timeout(STARTUP_TIMEOUT, store.propose(edit(1))).await;
    release.send(()).unwrap();
    assert_eq!(installed(result.unwrap().unwrap()).version, 2);
    let mut image = tokio::time::timeout(STARTUP_TIMEOUT, builder)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_same_snapshot(&mut before.snapshot, &mut image.snapshot);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopping_builder_interrupts_blocking_scan_before_publication() {
    let dir = tempdir().unwrap();
    let store = create(&dir.path().join("store.db")).await;
    bootstrap(&store).await;
    let (entered, release) = pause_snapshot_build(&store).await;
    let db = store.database.clone();
    let builder = tokio::spawn(async move { snapshot::build(&db).await });
    tokio::time::timeout(STARTUP_TIMEOUT, entered.notified())
        .await
        .unwrap();
    store.database.snapshot_build().stop();
    release.send(()).unwrap();
    let result = tokio::time::timeout(STARTUP_TIMEOUT, builder)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        result.err().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert!(snapshot::current(&store.database).await.unwrap().is_none());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn purge_beyond_durable_snapshot_preserves_log_and_boundary() {
    use openraft::{storage::RaftLogStorage, RaftLogReader};
    let dir = tempdir().unwrap();
    let store = create(&dir.path().join("store.db")).await;
    bootstrap(&store).await;
    let image = snapshot::build(&store.database).await.unwrap();
    store.propose(edit(1)).await.unwrap();
    let mut backend = crate::raft::Backend(store.database.clone());
    let tail = backend.get_log_state().await.unwrap().last_log_id.unwrap();
    let tail_range = tail.index..=tail.index;
    assert!(tail > image.meta.last_log_id.unwrap());
    assert!(backend.purge(tail).await.is_err());
    assert_eq!(purged(&store).await, None);
    assert_eq!(
        backend.try_get_log_entries(tail_range).await.unwrap()[0].log_id,
        tail
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn independently_applied_log_produces_identical_snapshot() {
    use crate::raft::Types;
    use openraft::{
        storage::{RaftLogStorage, RaftStateMachine},
        type_config::TypeConfigExt,
        RaftLogReader,
    };
    let dir = tempdir().unwrap();
    let source = create(&dir.path().join("store.db")).await;
    bootstrap(&source).await;
    source.propose(edit(1)).await.unwrap();
    let mut image = snapshot::build(&source.database).await.unwrap();
    let mut writer = crate::raft::Backend(source.database.clone());
    let entries = writer
        .try_get_log_entries(..=image.meta.last_log_id.unwrap().index)
        .await
        .unwrap();
    let mirror_dir = tempdir().unwrap();
    let mirror_path = mirror_dir.path().join("store.db");
    let marker = StoreMarker {
        node_id: Uuid::new_v4(),
        ..source.marker()
    };
    let mirror = Database::open(mirror_path.clone(), OpenMode::EmptyMember(marker), false).unwrap();
    mirror.run(|handle| {
        handle.connection.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE allowed_position (id INTEGER PRIMARY KEY);
             CREATE TABLE pending_position (id INTEGER REFERENCES allowed_position DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER reject_log_commit AFTER INSERT ON raft_log BEGIN
                 INSERT INTO pending_position VALUES (new.position);
             END;"
        ).unwrap();
        Ok(())
    }).await.unwrap();
    let mut backend = crate::raft::Backend(mirror.clone());
    let (sent, received) = Types::oneshot();
    assert!(backend
        .append(entries.clone(), openraft::storage::IOFlushed::signal(sent))
        .await
        .is_err());
    assert!(received.await.unwrap().is_err());
    mirror
        .run(|handle| {
            handle
                .connection
                .execute_batch("DROP TRIGGER reject_log_commit")
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let (sent, received) = Types::oneshot();
    let to_append = entries.clone();
    let append = tokio::spawn(async move {
        backend
            .append(to_append, openraft::storage::IOFlushed::signal(sent))
            .await
            .unwrap();
        backend
    });
    tokio::time::timeout(STARTUP_TIMEOUT, received)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // Observe the log on an independent connection as soon as the flush
    // callback completes, before invoking apply.
    let reader = Connection::open(&mirror_path).unwrap();
    let count: u32 = reader
        .query_row("SELECT count(*) FROM raft_log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count as usize, entries.len());
    assert_eq!(crate::raft::last_applied(&reader).unwrap(), None);
    drop(reader);
    let mut backend = append.await.unwrap();
    backend
        .apply(stream::iter(
            entries.into_iter().map(|entry| Ok((entry, None))),
        ))
        .await
        .unwrap();
    let mut rebuilt = snapshot::build(&mirror).await.unwrap();
    assert_same_snapshot(&mut image.snapshot, &mut rebuilt.snapshot);
    mirror.close().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn kill_on_both_sides_of_snapshot_install_commit() {
    let dir = tempdir().unwrap();
    let source = create(&dir.path().join("store.db")).await;
    bootstrap(&source).await;
    let mut old = snapshot::build(&source.database).await.unwrap();
    source.propose(edit(1)).await.unwrap();
    let mut incoming = snapshot::build(&source.database).await.unwrap();

    for (point, expected) in [
        ("snapshot_install_before", 0),
        ("snapshot_install_after", 1),
    ] {
        let target = tempdir().unwrap();
        let path = target.path().join("store.db");
        let marker = StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        };
        let receiver = SqliteStore::create_empty_member(&path, marker)
            .await
            .unwrap();
        snapshot::install(
            &receiver.database,
            old.meta.clone(),
            copy_snapshot(&mut old.snapshot),
        )
        .await
        .unwrap();
        receiver.shutdown().await.unwrap();
        fs::write(
            target.path().join("input.meta"),
            serde_json::to_vec(&incoming.meta).unwrap(),
        )
        .unwrap();
        std::io::copy(
            &mut copy_snapshot(&mut incoming.snapshot),
            &mut fs::File::create(target.path().join("input.snapshot")).unwrap(),
        )
        .unwrap();
        assert_eq!(kill_child(&path, point, Duration::ZERO), 0);
        let reopened = SqliteStore::open(&path, marker).await.unwrap();
        reopened
            .database
            .run(move |handle| {
                assert_durable_prefix(&handle.connection, expected);
                Ok(())
            })
            .await
            .unwrap();
        let selected = snapshot::current(&reopened.database)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            selected.meta,
            if expected == 0 {
                old.meta.clone()
            } else {
                incoming.meta.clone()
            }
        );
        reopened.shutdown().await.unwrap();
    }
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn plan_placement_loads_full_sqlite_snapshot() {
    use canaveral_domain::{
        Bucket, CapacityLedger, Collection, HostRole, Node, NodeActor, NodeBudgets, NodeCluster,
        Object, PlacementDecision, PlacementRequest, ReservationRequest, Resources, Transaction,
        WorkloadKind,
    };

    let directory = tempdir().unwrap();
    let control = Uuid::from_u128(10_000);
    let store = SqliteStore::create(
        directory.path().join("store.db"),
        OpenOptions {
            installation_id: Some(control),
            node_id: Some(control),
        },
    )
    .await
    .unwrap();
    store.propose(initialise(store.identity())).await.unwrap();
    // Load the large fixture in one transaction. Only the subsequent public
    // Store::read calls are measured, including Raft's read barrier and decoding.
    store
        .database
        .run(|handle| {
            let tx = handle
                .connection
                .unchecked_transaction()
                .map_err(database::sql_error)?;
            let mut rows = Rows::new(&tx, None);
            for index in 1..=1_000u128 {
                let node_id = Uuid::from_u128(index);
                let budget = Resources {
                    cpu_millicores: 1_000,
                    ..Resources::default()
                };
                let node = Node {
                    id: node_id,
                    name: "Placement fixture".into(),
                    created_at: AT,
                    version: 101,
                    inventory: NodeInventory {
                        platform: HostPlatform::Linux,
                        architecture: "aarch64".into(),
                        logical_cpus: 2,
                        memory_bytes: 4096,
                        disk: None,
                        os_name: None,
                        os_version: None,
                        virtualisation: None,
                        health: None,
                        gpu_memory_bytes: None,
                        reported_at: AT,
                    },
                    cluster: Box::new(NodeCluster {
                        ledger_revision: 101,
                        budgets: NodeBudgets {
                            permanent: budget,
                            ..NodeBudgets::default()
                        },
                        ..NodeCluster::default()
                    }),
                };
                let mut ledger = CapacityLedger {
                    revision: 101,
                    ..CapacityLedger::default()
                };
                for job in 0..100u128 {
                    let workload_id = Uuid::from_u128(100 * index + job);
                    ledger.reservations.insert(
                        workload_id,
                        ReservationRequest {
                            workload_id,
                            architecture: "aarch64".into(),
                            role: HostRole::Vm,
                            bucket: Bucket::Permanent,
                            organisation_id: None,
                            workload_kind: WorkloadKind::General,
                            preemptible: false,
                            resources: Resources {
                                cpu_millicores: 1,
                                ..Resources::default()
                            },
                            borrowed: Resources::default(),
                            failover: false,
                        },
                    );
                    rows.put(
                        RecordKey::AssignmentNode(workload_id),
                        Record::AssignmentNode(node_id),
                    )?;
                }
                rows.put(
                    RecordKey::Subject(Subject::Object(Object {
                        collection: Collection::Nodes,
                        id: node_id,
                    })),
                    Record::Resource(Resource::Node(node)),
                )?;
                rows.put(
                    RecordKey::CapacityLedger(node_id),
                    Record::CapacityLedger(ledger),
                )?;
            }
            tx.commit().map_err(database::sql_error)
        })
        .await
        .unwrap();

    let request = PlacementRequest {
        architecture: "aarch64".into(),
        role: HostRole::Vm,
        bucket: Bucket::Permanent,
        organisation_id: None,
        workload_kind: WorkloadKind::General,
        preemptible: false,
        resources: Resources {
            cpu_millicores: 1,
            ..Resources::default()
        },
        failover: false,
        required_node: None,
        excluded_nodes: Default::default(),
    };
    let start = Instant::now();
    for _ in 0..3 {
        let result = store
            .read(Query {
                actor: Actor::Node(NodeActor {
                    node_id: control,
                    incarnation: 1,
                }),
                at: AT,
                kind: QueryKind::PlanPlacement {
                    workload_id: Uuid::from_u128(1),
                    request: request.clone(),
                },
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result.value, View::PlacementDecision(PlacementDecision::Place {
            node, expected_revision: 101, ..
        }) if node.node_id == Uuid::from_u128(1))
        );
    }
    eprintln!(
        "SQLite PlanPlacement, 1000 nodes and 100000 reservations, 3 reads: {:?}",
        start.elapsed()
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn fresh_store_reaches_the_scheduler_format_with_earlier_state() {
    use canaveral_domain::{NodeActor, Transaction};

    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    let marker = store.marker();
    let Outcome::V1(Applied::Resource(Resource::Node(node))) =
        store.propose(initialise(store.identity())).await.unwrap()
    else {
        panic!("initialise did not return the node");
    };
    // A scheduler row written at the final format survives a restart.
    let workload_id = Uuid::from_u128(77);
    store
        .database
        .run(move |handle| {
            let tx = handle
                .connection
                .unchecked_transaction()
                .map_err(database::sql_error)?;
            Rows::new(&tx, None).put(
                RecordKey::AssignmentNode(workload_id),
                Record::AssignmentNode(node.id),
            )?;
            tx.commit().map_err(database::sql_error)
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();

    let db =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let version: u32 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!((version, database::SCHEMA_VERSION), (50, 50));
    // Schema 3 adds the epoch and schema 4 the bootstrap flag.
    let (epoch, bootstrap_pending, raft_format): (i64, bool, u32) = db
        .query_row(
            "SELECT epoch, bootstrap_pending, raft_format FROM identity WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (epoch, bootstrap_pending, raft_format),
        (database::sql_index(marker.epoch).unwrap(), false, 47)
    );
    for table in [
        "identity",
        "raft_log",
        "raft_state",
        "snapshot_chunks",
        "records",
        "changes",
        "change_bounds",
        "loss_positions",
        "loss_pins",
        "renewal_confirmations",
    ] {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert!(exists, "missing table {table}");
    }
    drop(db);

    let reopened = SqliteStore::open(&path, marker).await.unwrap();
    let result = reopened
        .read(Query {
            actor: Actor::Node(NodeActor {
                node_id: marker.node_id,
                incarnation: 1,
            }),
            at: AT,
            kind: QueryKind::AssignmentNode { workload_id },
        })
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result.value,
        View::AssignmentNode(Some(NodeActor { node_id, .. })) if node_id == marker.node_id
    ));
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn current_format_refuses_earlier_stores_before_replay() {
    use rusqlite::params;

    // Include the ephemeral queue, lease-key draft and permanent model.
    for (schema, format) in [
        (8u32, 5u32),
        (9, 6),
        (10, 7),
        (21, 18),
        (35, 32),
        (37, 34),
        (38, 35),
        (37, 36),
        (39, 34),
        (38, 36),
        (39, 35),
        (39, 37),
        (40, 36),
        (40, 37),
        (40, 38),
        (41, 37),
        (41, 38),
        (41, 39),
        (42, 38),
        (42, 39),
        (42, 40),
        (43, 39),
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("store.db");
        let id = Uuid::new_v4();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(include_str!("schema_v1.sql")).unwrap();
        db.execute_batch(&format!(
            "ALTER TABLE identity ADD COLUMN raft_format INTEGER NOT NULL DEFAULT {format};"
        ))
        .unwrap();
        db.execute(
            "INSERT INTO identity VALUES (1, ?1, ?1, ?2)",
            params![id.as_bytes().as_slice(), format],
        )
        .unwrap();
        db.execute_batch(include_str!("schema_v3.sql")).unwrap();
        db.execute_batch(
            "ALTER TABLE identity ADD COLUMN bootstrap_pending INTEGER NOT NULL DEFAULT 0;",
        )
        .unwrap();
        db.pragma_update(None, "application_id", 0x434e5653)
            .unwrap();
        db.pragma_update(None, "user_version", schema).unwrap();
        db.execute("INSERT INTO raft_log VALUES (0, x'00')", [])
            .unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        assert_eq!(
            SqliteStore::open(&path, OpenOptions::default()).await.err(),
            Some(OpenError::UnsupportedRaftFormat {
                found_schema: schema,
                expected_schema: database::SCHEMA_VERSION,
                found_format: format,
                expected_format: database::RAFT_FORMAT,
            })
        );
        assert!(fs::read(&path).unwrap() == before);
    }
}

#[tokio::test]
async fn clock_proposals_are_local_to_standalone_until_term_provenance_exists() {
    let tick = command(
        Actor::Internal,
        50,
        None,
        Mutation::AdvanceClock {
            expected_at: AT,
            elapsed_seconds: 1,
        },
    );
    let directory = tempdir().unwrap();
    let standalone = create(&directory.path().join("clock.db")).await;
    bootstrap(&standalone).await;
    assert!(standalone.ephemeral_clock_available().await.unwrap());
    assert!(
        !matches_identity(&tick, standalone.identity()),
        "forwarded clock must be refused"
    );
    assert_eq!(
        standalone.propose(tick.clone()).await.unwrap(),
        Applied::Empty.into()
    );
    let peek_clock = Query {
        actor: Actor::Internal,
        at: 0,
        kind: QueryKind::Clock,
    };
    assert_eq!(
        standalone
            .read(peek_clock.clone())
            .await
            .unwrap()
            .unwrap()
            .value,
        View::Clock(AT + 1)
    );
    standalone.shutdown().await.unwrap();

    // A store that is not the sole voter refuses a tick before Raft.
    let directory = tempdir().unwrap();
    let member = SqliteStore::create_empty_member(
        directory.path().join("clock.db"),
        StoreMarker {
            installation_id: Uuid::new_v4(),
            node_id: Uuid::new_v4(),
            epoch: 1,
        },
    )
    .await
    .unwrap();
    assert!(!member.ephemeral_clock_available().await.unwrap());
    let endpoints = member
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::ServiceEndpoints {
                object: Object {
                    id: Uuid::nil(),
                    collection: Collection::Permanent {
                        project: ProjectScope {
                            organisation_id: Uuid::nil(),
                            project_id: Uuid::nil(),
                        },
                        resource_kind: PermanentKind::Service,
                    },
                },
                consumer: None,
                after: None,
                limit: 1,
            },
        })
        .await
        .unwrap();
    assert_eq!(endpoints.unwrap_err(), ErrorCode::ServiceClockUnavailable);
    let before = member.health().await.unwrap().last_applied;
    assert_eq!(
        member.propose(tick).await.unwrap(),
        Applied::Rejected(ErrorCode::InvalidRequest).into()
    );
    assert_eq!(member.health().await.unwrap().last_applied, before);
    member.shutdown().await.unwrap();
}

async fn assert_snapshot_restores(source: &SqliteStore, keys: impl IntoIterator<Item = RecordKey>) {
    use std::io::{Read, Seek};
    let marker = StoreMarker {
        node_id: Uuid::new_v4(),
        ..source.marker()
    };
    // Snapshot into an isolated receiver. Adding a learner here would
    // revoke standalone clock authority for the rest of the scenario.
    let mut image = snapshot::build(&source.database).await.unwrap();
    image.snapshot.rewind().unwrap();
    let mut magic = [0; 8];
    image.snapshot.read_exact(&mut magic).unwrap();
    assert_eq!(&magic, b"CNVSNP42");
    let dir = tempdir().unwrap();
    let restored = SqliteStore::create_empty_member(dir.path().join("restored.db"), marker)
        .await
        .unwrap();
    snapshot::install(
        &restored.database,
        image.meta.clone(),
        copy_snapshot(&mut image.snapshot),
    )
    .await
    .unwrap();
    for key in keys {
        let expected = source
            .database
            .snapshot({
                let key = key.clone();
                move |rows| rows.get(&key)
            })
            .await
            .unwrap();
        assert!(
            expected.is_some(),
            "expected a committed record for {key:?}"
        );
        let actual = restored
            .database
            .snapshot(move |rows| rows.get(&key))
            .await
            .unwrap();
        assert_eq!(actual, expected);
    }
    let mut rebuilt = snapshot::build(&restored.database).await.unwrap();
    assert_same_snapshot(&mut image.snapshot, &mut rebuilt.snapshot);
    restored.shutdown().await.unwrap();
}

#[tokio::test]
async fn ingress_records_survive_snapshot_install() {
    let dir = tempdir().unwrap();
    let id = Uuid::from_u128(1);
    let source = SqliteStore::create(
        dir.path().join("store.db"),
        OpenOptions {
            installation_id: Some(id),
            node_id: Some(id),
        },
    )
    .await
    .unwrap();
    let source_ref = &source;
    canaveral_domain::testing::ingress_conformance_at_checkpoint(
        source_ref,
        AT,
        |route| async move {
            let project = route.collection.project().unwrap();
            assert_snapshot_restores(
                source_ref,
                [
                    RecordKey::IngressClaim(route),
                    RecordKey::IngressNode(canaveral_domain::NodeActor {
                        node_id: id,
                        incarnation: 1,
                    }),
                    RecordKey::IngressPort(9000),
                    RecordKey::IngressProject(project),
                    RecordKey::IngressDelegation(project),
                    RecordKey::ProjectNetwork(project),
                ],
            )
            .await;
        },
    )
    .await;
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn hostname_records_survive_snapshot_install() {
    let dir = tempdir().unwrap();
    let id = Uuid::from_u128(1);
    let source = SqliteStore::create(
        dir.path().join("store.db"),
        OpenOptions {
            installation_id: Some(id),
            node_id: Some(id),
        },
    )
    .await
    .unwrap();
    canaveral_domain::testing::hostname_conformance(&source, AT, async |route, released| {
        if released {
            assert_snapshot_restores(
                &source,
                [
                    RecordKey::HostnameClaim(route),
                    RecordKey::HostnameEpoch("app.example.com".into()),
                    RecordKey::HostnameEpochMaintenance,
                    RecordKey::HostnameEpochPruneQueue(0),
                ],
            )
            .await;
            return;
        }
        let project = route.collection.project().unwrap();
        let Some(Record::HostnameClaim(claim)) = source
            .database
            .snapshot(move |rows| rows.get(&RecordKey::HostnameClaim(route)))
            .await
            .unwrap()
        else {
            panic!("expected hostname claim before snapshot")
        };
        assert_snapshot_restores(
            &source,
            [
                RecordKey::HostnameClaim(route),
                RecordKey::HostnameOwner("app.example.com".into()),
                RecordKey::HostnameOrder(route, claim.generation),
                RecordKey::NodeHostnames(canaveral_domain::NodeActor {
                    node_id: id,
                    incarnation: 1,
                }),
                RecordKey::NodeHostnameRoutes(canaveral_domain::NodeActor {
                    node_id: id,
                    incarnation: 1,
                }),
                RecordKey::ProjectHostnames(project),
                RecordKey::SharedWebListeners(id),
                RecordKey::SharedWebPort(443),
                RecordKey::HostnameOrders(Some(project)),
                RecordKey::HostnameOrders(None),
                RecordKey::HostnameLimits,
            ],
        )
        .await;
    })
    .await;
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn sealed_hostname_keys_survive_snapshot_without_plaintext() {
    use canaveral_domain::{
        AcmeEnvironment, HostnameAcmeAccountUpdate, HostnameCertificate,
        HostnameCertificateLifetime, HostnameCertificateMaterial, HostnameWrappingKeyCheck,
        HostnameWrappingKeyIssue, HostnameWrappingKeyStatus, Transaction, WrappedHostnameKey,
    };
    use std::io::{Read, Seek};

    // Test vector under an all-4 key with zero nonce and AAD "fixture account".
    const PLAINTEXT: &[u8] = b"fixture-only PKCS8 sentinel for snapshot checks";
    let encrypted = WrappedHostnameKey {
        version: 1,
        nonce: [0; 12],
        ciphertext: vec![
            187, 1, 180, 118, 210, 230, 211, 58, 164, 230, 81, 96, 115, 250, 3, 210, 67, 73, 157,
            37, 63, 7, 29, 174, 222, 81, 87, 202, 139, 223, 131, 84, 140, 69, 95, 186, 206, 32,
            176, 230, 79, 196, 183, 40, 108, 48, 135, 98, 153, 8, 4, 112, 178, 161, 173, 74, 229,
            229, 144, 72, 130, 67, 227,
        ],
    };
    let directory = tempdir().unwrap();
    let source = create(&directory.path().join("store.db")).await;
    assert!(matches!(
        source.propose(initialise(source.identity())).await.unwrap(),
        Outcome::V1(Applied::Resource(_))
    ));
    for tag in [[6; 32], [7; 32]] {
        assert_eq!(
            source
                .propose(command(
                    Actor::Internal,
                    1,
                    None,
                    Mutation::CheckHostnameWrappingKey {
                        check: HostnameWrappingKeyCheck::Present(tag)
                    },
                ))
                .await
                .unwrap(),
            Outcome::V1(Applied::Empty)
        );
    }
    let check = RecordKey::HostnameWrappingKey;
    assert_eq!(
        source
            .database
            .snapshot(|rows| rows.get(&RecordKey::HostnameWrappingKey))
            .await
            .unwrap(),
        Some(Record::HostnameWrappingKey(HostnameWrappingKeyStatus {
            tag: Some([6; 32]),
            issue: Some(HostnameWrappingKeyIssue::Mismatch),
        }))
    );
    let account = RecordKey::HostnameAcmeAccount(AcmeEnvironment::Production);
    assert_eq!(
        source
            .propose(command(
                Actor::Internal,
                1,
                None,
                Mutation::UpdateHostnameAcmeAccount {
                    environment: AcmeEnvironment::Production,
                    expected_revision: 0,
                    update: HostnameAcmeAccountUpdate::Prepare {
                        key: encrypted.clone()
                    },
                }
            ))
            .await
            .unwrap(),
        Outcome::V1(Applied::Empty)
    );
    let route = Object {
        collection: Collection::Permanent {
            project: ProjectScope {
                organisation_id: Uuid::from_u128(2),
                project_id: Uuid::from_u128(3),
            },
            resource_kind: PermanentKind::Route,
        },
        id: Uuid::from_u128(4),
    };
    let material = RecordKey::HostnameCertificateMaterial(route, 1);
    source
        .database
        .run({
            let material = material.clone();
            move |handle| {
                Rows::new(&handle.connection, None).put(
                    material,
                    Record::HostnameCertificateMaterial(Box::new(HostnameCertificateMaterial {
                        certificate: HostnameCertificate {
                            attempt_id: Uuid::from_u128(5),
                            lifetime: HostnameCertificateLifetime {
                                not_before: AT,
                                expires_at: AT + 300,
                            },
                        },
                        chain_pem: "fixture public chain".into(),
                        key: encrypted,
                    })),
                )
            }
        })
        .await
        .unwrap();

    let mut image = snapshot::build(&source.database).await.unwrap();
    image.snapshot.rewind().unwrap();
    let mut bytes = Vec::new();
    image.snapshot.read_to_end(&mut bytes).unwrap();
    let json = serde_json::to_vec(PLAINTEXT).unwrap();
    assert!(!bytes
        .windows(PLAINTEXT.len())
        .any(|window| window == PLAINTEXT));
    assert!(!bytes.windows(json.len()).any(|window| window == json));
    assert_snapshot_restores(&source, [check, account, material]).await;
    source.shutdown().await.unwrap();
}
