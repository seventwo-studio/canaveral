use super::*;
use canaveral_domain::{
    testing::store_conformance_at_with_clock, Actor, CredentialKind, Fingerprint, HostPlatform,
    Installation, KeyAction, NodeInventory, Operation, PasswordHash, ProjectScope, QueryKind,
    Reader, ReceiptKey, ReceiptPrincipal, Record, RecordKey, Resource, SetupGrant, Subject,
    Verifier, RECEIPT_QUOTA, RECEIPT_REPLAY_WINDOW,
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

fn operator() -> Actor {
    Actor::Session(verifier(CredentialKind::Session))
}

fn operator_id() -> Uuid {
    verifier(CredentialKind::Setup).setup_account_id()
}

fn command(actor: Actor, seq: u64, if_match: Option<u64>, mutation: Mutation) -> Command {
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

fn initialise(identity: Identity) -> Command {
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

async fn bootstrap(store: &SqliteStore) {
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

fn edit(seq: u64) -> Command {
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

async fn read_installation(store: &SqliteStore) -> Versioned<View> {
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

async fn create(path: &Path) -> SqliteStore {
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
        (5, 2),
        (6, 3),
        (7, 4),
        (8, 5),
        (9, 6),
        (database::SCHEMA_VERSION, 1),
        (database::SCHEMA_VERSION, 2),
        (database::SCHEMA_VERSION, 99),
    ] {
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "user_version", schema).unwrap();
        db.execute("UPDATE identity SET raft_format = ?1", [found])
            .unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        assert_eq!(
            SqliteStore::open(&path, OpenOptions::default()).await.err(),
            Some(OpenError::UnsupportedRaftFormat {
                found,
                supported: 7
            }),
            "schema {schema}, Raft format {found}"
        );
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
}

pub(crate) enum Fault {
    Park(Point),
    ScanWal {
        directory: PathBuf,
        needles: Vec<String>,
    },
}

impl Fault {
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

    seed_clock(&store, AT + RECEIPT_REPLAY_WINDOW).await;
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
    let mut child = ChildGuard(
        Process::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::crash_child", "--nocapture"])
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
            assert_eq!(acked, FIRST_ACKS);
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
async fn ephemeral_queue_and_lease_survive_sqlite_restart() {
    use canaveral_domain::{
        Collection, EphemeralKind, EphemeralSpec, EphemeralState, ImageSource, NodeActor,
        NodeBudgets, Object, Resources, WorkloadKind,
    };

    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = create(&path).await;
    bootstrap(&store).await;
    let node = NodeActor {
        node_id: store.identity().node_id,
        incarnation: 1,
    };
    let project = ProjectScope {
        organisation_id: Uuid::from_u128(101),
        project_id: Uuid::from_u128(102),
    };
    let request_id = Uuid::from_u128(103);
    let lease_id = Uuid::from_u128(104);
    let cpu = Resources {
        cpu_millicores: 100,
        ..Resources::default()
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
                spec: EphemeralSpec {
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
                },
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
            },
        ),
        (
            Actor::Node(node),
            Mutation::DestroyEphemeral {
                project,
                request_id,
                lease_id,
            },
        ),
    ] {
        let outcome = store
            .propose(command(actor, 30, None, mutation))
            .await
            .unwrap();
        assert!(
            matches!(
                outcome,
                Outcome::V1(Applied::Resource(Resource::Ephemeral(_)))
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
