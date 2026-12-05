use super::*;
use canaveral_domain::{
    testing::store_conformance, Actor, CredentialKind, Fingerprint, HostPlatform, Installation,
    KeyAction, NodeInventory, Operation, PasswordHash, ProjectScope, QueryKind, Reader, ReceiptKey,
    ReceiptPrincipal, Record, RecordKey, Resource, SetupGrant, Subject, Verifier,
};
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
    Command::V1(canaveral_domain::CommandV1 {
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
                reported_at: AT,
            },
            operator_setup: SetupGrant {
                id: Uuid::from_u128(10),
                verifier: verifier(CredentialKind::Setup),
                expires_at: AT + 100,
            },
        },
    )
}

async fn bootstrap(store: &SqliteStore) {
    assert_eq!(
        store.propose(initialise(store.identity())).await,
        Ok(Applied::Empty.into())
    );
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

#[tokio::test]
async fn domain_conformance() {
    let directory = tempdir().unwrap();
    // The conformance fixture submits Initialise with these explicit IDs.
    let id = Uuid::from_u128(1);
    let store = SqliteStore::open(
        directory.path().join("store.db"),
        OpenOptions {
            installation_id: Some(id),
            node_id: Some(id),
        },
    )
    .await
    .unwrap();
    store_conformance(&store).await;
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_after_commit() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = open(&path).await;
    let identity = store.identity();
    bootstrap(&store).await;
    assert_eq!(installed(store.propose(edit(1)).await.unwrap()).version, 2);
    let view = read_installation(&store).await;
    let health = store.health().await.unwrap();
    assert_eq!(health.schema_version, 1);
    assert!(health.size_bytes > 0);
    store.shutdown().await.unwrap();

    let reopened = open(&path).await;
    assert_eq!(reopened.identity(), identity);
    assert_eq!(read_installation(&reopened).await, view);
    assert!(reopened.health().await.unwrap().last_applied >= health.last_applied);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicate_command() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = open(&path).await;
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
    let store = open(&path).await;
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
    db.pragma_update(None, "user_version", 2).unwrap();
    drop(db);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        SqliteStore::open(&path, OpenOptions::default()).await.err(),
        Some(OpenError::NewerSchema {
            found: 2,
            supported: 1
        })
    );
    assert!(bytes == fs::read(&path).unwrap());

    let unrelated = directory.path().join("other.db");
    Connection::open(&unrelated)
        .unwrap()
        .execute("CREATE TABLE unrelated (id INTEGER)", [])
        .unwrap();
    assert_eq!(
        SqliteStore::open(&unrelated, OpenOptions::default())
            .await
            .err(),
        Some(OpenError::ForeignDatabase)
    );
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
    ScanJournal {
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
            Self::ScanJournal { directory, needles } if point == Point::MidApply => {
                scan_credentials(directory, needles, true);
            }
            _ => {}
        }
    }
}

fn scan_credentials(directory: &Path, needles: &[String], expect_journal: bool) {
    let mut journal = false;
    for file in fs::read_dir(directory).unwrap() {
        let path = file.unwrap().path();
        journal |= path.as_os_str().to_string_lossy().ends_with("-journal");
        let bytes = fs::read(&path).unwrap();
        for needle in needles {
            assert!(
                !bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes()),
                "plaintext credential found in a SQLite artifact",
            );
        }
    }
    assert!(
        !expect_journal || journal,
        "the rollback journal was not inspected"
    );
}

#[tokio::test]
async fn no_plaintext_credentials() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = open(&path).await;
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
                setup: grant,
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
    let fault = Fault::ScanJournal {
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
    let store = open(&path).await;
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
    for seq in FIRST_ACKS + 1..=512 {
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

fn kill_child(path: &Path, case: &str) -> u64 {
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
            let jitter = Uuid::new_v4().as_bytes()[0] as u64;
            thread::sleep(Duration::from_micros(jitter * 137));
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
    for case in [
        "before_append",
        "after_append",
        "mid_apply",
        "after_apply",
        "random",
        "random",
        "random",
        "random",
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("store.db");
        let store = open(&path).await;
        bootstrap(&store).await;
        store.shutdown().await.unwrap();

        let acked = kill_child(&path, case);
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
}

#[tokio::test]
#[ignore = "local durable write measurement"]
async fn measure_durable_proposals() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("store.db");
    let store = open(&path).await;
    bootstrap(&store).await;
    let commands = 10_000;
    let start = Instant::now();
    for seq in 1..=commands {
        assert_eq!(
            installed(store.propose(edit(seq)).await.unwrap()).version,
            seq + 1
        );
        if seq % 2_500 == 0 && seq < commands {
            println!("{seq}/{commands} proposals acknowledged");
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let health = store.health().await.unwrap();
    store
        .database
        .run(|handle| {
            let rows = Rows::new(&handle.connection, None);
            let (floor, latest) = rows.change_bounds()?;
            assert_eq!(latest, Cursor(10_002));
            assert_eq!(floor, Cursor(10_002 - 4_096));
            Ok(())
        })
        .await
        .unwrap();
    println!(
        "{commands} serial mutations in {elapsed:.3}s, {:.1} proposals/s, {} bytes on disk",
        commands as f64 / elapsed,
        health.size_bytes
    );
    store.shutdown().await.unwrap();
}
