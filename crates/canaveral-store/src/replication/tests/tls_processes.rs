use super::*;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    SanType,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    RootCertStore,
};
use serde_json::{json, Value};
use std::{
    io::Write,
    os::unix::{fs::OpenOptionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
};

const SEED: u64 = 94;
const PREFIX: &str = "CANAVERAL_TLS_FIXTURE ";
const LIMIT: Duration = Duration::from_secs(240);

/// Records each removed control authority in the same transaction as the
/// membership change, so a crash leaves both or neither.
struct DomainRemovalFixture;

impl MembershipDomainEffect for DomainRemovalFixture {
    fn version(&self) -> &str {
        "test-removal/1"
    }

    fn eligible_learner(
        &self,
        _: Option<&canaveral_domain::Node>,
        _: &Peer,
        _: &canaveral_domain::PublicControlCa,
        _: Option<&[u8]>,
    ) -> bool {
        true
    }

    fn remove_control_authority(
        &self,
        rows: &mut dyn canaveral_domain::Transaction,
        identity: PeerIdentity,
        _: LogPosition,
    ) -> canaveral_domain::StorageResult<()> {
        rows.put(
            canaveral_domain::RecordKey::AssignmentNode(identity.node_id),
            canaveral_domain::Record::AssignmentNode(identity.node_id),
        )
    }
}

fn timing_seed() -> u64 {
    std::env::var("CANAVERAL_TLS_TEST_TIMING_SEED").map_or(SEED, |seed| {
        seed.parse()
            .expect("invalid CANAVERAL_TLS_TEST_TIMING_SEED")
    })
}

fn issuer() -> CertifiedIssuer<'static, KeyPair> {
    named_issuer("Canaveral TLS fixture CA")
}

fn named_issuer(name: &str) -> CertifiedIssuer<'static, KeyPair> {
    let mut parameters = CertificateParams::default();
    parameters.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    parameters
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    CertifiedIssuer::self_signed(parameters, KeyPair::generate().unwrap()).unwrap()
}

fn certificate(
    issuer: &CertifiedIssuer<'_, KeyPair>,
    identity: PeerIdentity,
) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    certificate_until(issuer, identity, None)
}

/// A leaf certificate, valid until `not_after` seconds after the Unix epoch
/// when given.
fn certificate_until(
    issuer: &CertifiedIssuer<'_, KeyPair>,
    identity: PeerIdentity,
    not_after: Option<u64>,
) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let mut params = CertificateParams::new(vec![identity.certificate_dns_name()]).unwrap();
    if let Some(seconds) = not_after {
        params.not_after = x509_parser::time::ASN1Time::from_timestamp(seconds as i64)
            .unwrap()
            .to_datetime();
    }
    params
        .subject_alt_names
        .push(SanType::URI(identity.certificate_uri().try_into().unwrap()));
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ClientAuth,
        ExtendedKeyUsagePurpose::ServerAuth,
    ];
    let key = KeyPair::generate().unwrap();
    let leaf = params.signed_by(&key, issuer).unwrap();
    (
        leaf.der().clone(),
        PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    )
}

fn roots(cert: CertificateDer<'static>) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add(cert).unwrap();
    roots
}

fn write_private(path: &Path, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

struct Fixture {
    directory: tempfile::TempDir,
    identities: [PeerIdentity; 3],
    issuer: CertifiedIssuer<'static, KeyPair>,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let identities = std::array::from_fn(|i| PeerIdentity {
            installation_id: Uuid::from_u128(65_000 + u128::from(SEED)),
            node_id: Uuid::from_u128(200 + i as u128),
            epoch: 1,
            incarnation: 1,
        });
        // Child processes sign trust checkpoints with the parent's control keys.
        for (index, key) in control_fixture_keys().iter().enumerate() {
            write_private(
                &directory
                    .path()
                    .join(format!("control-fixture-{index}.pk8")),
                key,
            );
        }
        let issuer = issuer();
        write_private(&directory.path().join("ca.der"), issuer.der().as_ref());
        for (index, identity) in identities.iter().enumerate() {
            let path = directory.path().join(index.to_string());
            std::fs::create_dir(&path).unwrap();
            let (cert, key) = certificate(&issuer, *identity);
            write_private(&path.join("cert.der"), cert.as_ref());
            write_private(&path.join("key.der"), key.secret_der());
        }
        Self {
            directory,
            identities,
            issuer,
        }
    }

    fn reincarnate(&mut self, index: usize) {
        self.identities[index].incarnation += 1;
        let path = self.path(index);
        let (cert, key) = certificate(&self.issuer, self.identities[index]);
        for (name, bytes) in [("cert.der", cert.as_ref()), ("key.der", key.secret_der())] {
            std::fs::remove_file(path.join(name)).unwrap();
            write_private(&path.join(name), bytes);
        }
    }

    fn path(&self, index: usize) -> PathBuf {
        self.directory.path().join(index.to_string())
    }

    async fn start(
        &self,
        index: usize,
        mode: &str,
        address: Option<SocketAddr>,
        seeds: &[Peer],
    ) -> Process {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "replication::tests::tls_processes::tls_child",
                "--nocapture",
            ])
            .env("CANAVERAL_TLS_TEST_DIRECTORY", self.path(index))
            .env("CANAVERAL_TLS_TEST_MODE", mode)
            .env(
                "CANAVERAL_TLS_TEST_LISTEN",
                address.map_or_else(|| "127.0.0.1:0".to_owned(), |address| address.to_string()),
            )
            .env(
                "CANAVERAL_TLS_TEST_SEEDS",
                serde_json::to_string(seeds).unwrap(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready = next_response(&mut output).await;
        let endpoint: SocketAddr = ready["listen"].as_str().unwrap().parse().unwrap();
        assert!(endpoint.ip().is_loopback(), "seed {SEED}");
        Process {
            child,
            input,
            output,
            peer: Peer {
                identity: self.identities[index],
                addresses: vec![endpoint],
            },
        }
    }
}

struct Process {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    peer: Peer,
}

impl Process {
    async fn await_parked_append(&mut self) {
        tokio::time::timeout(TEST_TIMEOUT, async {
            while let Some(line) = self.output.next_line().await.unwrap() {
                if line == "STORE_CHILD PARKED" {
                    return;
                }
            }
            panic!("seed {SEED}: follower ended before its append callback");
        })
        .await
        .unwrap_or_else(|_| panic!("seed {SEED}: follower append fault was not reached"));
    }

    async fn send(&mut self, message: &Value) {
        let mut line = serde_json::to_vec(message).unwrap();
        line.push(b'\n');
        self.input.write_all(&line).await.unwrap();
        self.input.flush().await.unwrap();
    }

    async fn ask(&mut self, message: Value) -> Value {
        self.send(&message).await;
        let value = next_response(&mut self.output).await;
        assert!(
            value["error"].is_null(),
            "seed {SEED}: {message} failed: {value}"
        );
        value
    }

    async fn edit_receipt(&mut self, sequence: u64) -> Value {
        // The operation ID is derived from sequence. A transient transport
        // failure or unsettled election leaves its commit status unknown.
        tokio::time::timeout(LIMIT, async {
            loop {
                self.send(&json!({"action":"edit", "sequence":sequence}))
                    .await;
                let reply = next_response(&mut self.output).await;
                if reply["error"] != "Unavailable" {
                    assert!(
                        reply["error"].is_null(),
                        "seed {SEED}: edit {sequence}: {reply}"
                    );
                    return reply;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {SEED}: edit {sequence} never returned a receipt"))
    }

    async fn kill(&mut self) {
        self.child.start_kill().unwrap();
        assert_eq!(
            self.child.wait().await.unwrap().signal(),
            Some(9),
            "seed {SEED}"
        );
    }

    async fn close(mut self) {
        self.ask(json!({"action":"shutdown"})).await;
        assert!(self.child.wait().await.unwrap().success(), "seed {SEED}");
    }
}

async fn next_response(lines: &mut Lines<BufReader<ChildStdout>>) -> Value {
    tokio::time::timeout(LIMIT, async {
        while let Some(line) = lines.next_line().await.expect("TLS fixture stdout") {
            if let Some(message) = line.strip_prefix(PREFIX) {
                return serde_json::from_str(message).unwrap();
            }
        }
        panic!("seed {SEED}: TLS fixture closed stdout");
    })
    .await
    .unwrap_or_else(|_| panic!("seed {SEED}: TLS fixture timed out"))
}

fn response(value: Value) {
    println!("{PREFIX}{value}");
    std::io::stdout().flush().unwrap();
}

#[tokio::test]
async fn tls_child() {
    let Some(directory) = std::env::var_os("CANAVERAL_TLS_TEST_DIRECTORY").map(PathBuf::from)
    else {
        return;
    };
    let listen = std::env::var("CANAVERAL_TLS_TEST_LISTEN")
        .unwrap()
        .parse()
        .unwrap();
    let ca =
        CertificateDer::from(std::fs::read(directory.parent().unwrap().join("ca.der")).unwrap());
    let cert = CertificateDer::from(std::fs::read(directory.join("cert.der")).unwrap());
    let key = PrivatePkcs8KeyDer::from(std::fs::read(directory.join("key.der")).unwrap()).into();
    let tls = Arc::new(
        TlsTransport::bind(listen, roots(ca), vec![cert], key)
            .await
            .unwrap(),
    );
    let address = tls.local_addr().unwrap();
    let identity = tls.identity();
    let marker = StoreMarker {
        installation_id: identity.installation_id,
        node_id: identity.node_id,
        epoch: identity.epoch,
    };
    let mut replication = ReplicationOptions::new(tls.clone());
    replication.timing_seed = timing_seed();
    replication.advertised_addresses = vec![address];
    replication.seed_peers =
        serde_json::from_str(&std::env::var("CANAVERAL_TLS_TEST_SEEDS").unwrap()).unwrap();
    let managed = directory.parent().unwrap().join("managed").is_file();
    if managed {
        replication.bootstrap_ca = Some(control_ca(0));
        replication.membership_domain_effect = Some(Arc::new(DomainRemovalFixture));
    }
    let state_dir = directory.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let db = state_dir.join("store.db");
    let policy = CompactionOptions {
        entries: None,
        bytes: None,
        retained_entries: 0,
    };
    let store = match std::env::var("CANAVERAL_TLS_TEST_MODE").unwrap().as_str() {
        "bootstrap" => {
            SqliteStore::create_replicated(
                db,
                StartupOptions {
                    identity: OpenOptions::default(),
                    compaction: policy,
                },
                replication,
            )
            .await
        }
        "empty" => {
            SqliteStore::create_replicated_learner(
                db,
                StartupOptions {
                    identity: marker,
                    compaction: policy,
                },
                replication,
            )
            .await
        }
        "open" => {
            SqliteStore::open_replicated(
                db,
                StartupOptions {
                    identity: crate::OpenIdentity::Marker(marker),
                    compaction: policy,
                },
                replication,
            )
            .await
        }
        _ => panic!("seed {SEED}: invalid TLS fixture mode"),
    }
    .unwrap_or_else(|error| panic!("seed {SEED}: TLS store startup {error}"));
    response(json!({"listen":address, "node":identity.node_id}));
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        let request: Value = serde_json::from_str(&line).unwrap();
        let result = match request["action"].as_str().unwrap() {
            "unknownIssuerRejections" => json!(tls.unknown_issuer_rejections()),
            "bootstrap" => {
                bootstrap(&store).await;
                json!({"ok":true})
            }
            "add" => {
                let peer: Peer = serde_json::from_value(request["peer"].clone()).unwrap();
                let revision = store.view().await.unwrap().effective.revision.unwrap();
                let index = if managed {
                    let index = request["ca"].as_u64().unwrap() as usize;
                    let intent = MembershipIntent {
                        operation_id: Uuid::from_u128(u128::from(revision.index) + 1000),
                        expected_revision: revision,
                        change: MembershipChange::AddLearner {
                            peer,
                            ca: control_ca(index),
                            endpoints: vec![format!("127.0.0.1:87{index}").parse().unwrap()],
                            leaf_spki: None,
                        },
                    };
                    store.prepare_membership(intent.clone()).await.unwrap();
                    store
                        .apply_membership(intent.operation_id, revision)
                        .await
                        .unwrap()
                        .position
                        .index
                } else {
                    store.add_learner(peer, revision).await.unwrap().index
                };
                json!({"index":index})
            }
            "promote" => {
                let voters: BTreeSet<Uuid> =
                    serde_json::from_value(request["voters"].clone()).unwrap();
                let revision = store.view().await.unwrap().effective.revision.unwrap();
                let index = if managed {
                    let intent = MembershipIntent {
                        operation_id: Uuid::from_u128(u128::from(revision.index) + 1000),
                        expected_revision: revision,
                        change: MembershipChange::Transition {
                            voters,
                            departing: Default::default(),
                        },
                    };
                    store.prepare_membership(intent.clone()).await.unwrap();
                    apply_test_membership(&store, intent.operation_id, revision)
                        .await
                        .unwrap()
                        .position
                        .index
                } else {
                    store
                        .transition(vec![voters], revision)
                        .await
                        .unwrap()
                        .index
                };
                json!({"index":index})
            }
            "prepareControl" => {
                let intent = serde_json::from_value(request["intent"].clone()).unwrap();
                json!({"position":store.prepare_membership(intent).await.unwrap()})
            }
            "applyControl" => {
                let operation_id = serde_json::from_value(request["operation"].clone()).unwrap();
                let revision = serde_json::from_value(request["revision"].clone()).unwrap();
                match apply_test_membership(&store, operation_id, revision).await {
                    Ok(receipt) => json!({"receipt":receipt}),
                    Err(error) => json!({"error":format!("{error:?}")}),
                }
            }
            "revision" => {
                json!({"revision":store.view().await.unwrap().committed.revision})
            }
            "parkControl" => {
                let point = match request["point"].as_str().unwrap() {
                    "joint-flush" => crate::tests::Point::AfterJointFlush,
                    "joint-commit" => crate::tests::Point::AfterJointCommit,
                    "before-final" => crate::tests::Point::BeforeFinalCommit,
                    "after-final" => crate::tests::Point::AfterFinalCommit,
                    _ => panic!("unknown membership crash point"),
                };
                store
                    .database
                    .run(move |handle| {
                        handle.fault = Some(crate::tests::Fault::Park(point));
                        Ok(())
                    })
                    .await
                    .unwrap();
                json!({"ok":true})
            }
            "wait" => {
                let position = request["index"].as_u64().unwrap();
                store
                    .raft
                    .wait(Some(LIMIT))
                    .applied_index_at_least(Some(position), "TLS fixture applied")
                    .await
                    .unwrap();
                let health = store.health().await.unwrap();
                json!({"applied":health.last_applied, "snapshotIndex": health.snapshot_last_index, "snapshotSize": health.snapshot_size_bytes})
            }
            "status" => {
                let leader = store
                    .raft
                    .with_raft_state(move |state| {
                        let term = state.vote_ref().leader_id().term();
                        state.server_state == ServerState::Leader
                            && state
                                .local_committed()
                                .is_some_and(|id| id.committed_leader_id().term() == term)
                    })
                    .await
                    .unwrap();
                json!({"leader":leader, "applied":store.health().await.unwrap().last_applied})
            }
            "oldVoterProbe" => {
                let peer: Peer = serde_json::from_value(request["peer"].clone()).unwrap();
                let lane = store.replication.as_ref().unwrap();
                let vote = store
                    .raft
                    .with_raft_state(|state| *state.vote_ref())
                    .await
                    .unwrap();
                let answer = tokio::time::timeout(TEST_TIMEOUT, async {
                    loop {
                        let rpc = Request::Append(
                            AppendEntriesRequest {
                                vote,
                                prev_log_id: None,
                                entries: Vec::new(),
                                leader_commit: None,
                            },
                            false,
                        );
                        if let Ok(answer) = lane.rpc(&peer, rpc, RPC_TIMEOUT).await {
                            break answer;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("seed {SEED}: old-voter probe never received a reply"));
                assert!(
                    matches!(answer, Response::MissingHistory),
                    "seed {SEED}: wiped voter accepted its history back"
                );
                json!({"ok":true})
            }
            "parkAppend" => {
                let point = if request["before"] == true {
                    crate::tests::Point::BeforeAppend
                } else {
                    crate::tests::Point::AfterAppend
                };
                store
                    .database
                    .run(move |handle| {
                        handle.fault = Some(crate::tests::Fault::Park(point));
                        Ok(())
                    })
                    .await
                    .unwrap();
                json!({"ok":true})
            }
            "edit" => {
                let seq = request["sequence"].as_u64().unwrap();
                match store.propose(edit(seq)).await {
                    Ok(outcome) => {
                        json!({"outcome":outcome,"index":store.health().await.unwrap().last_applied})
                    }
                    Err(error) => json!({"error":format!("{error:?}")}),
                }
            }
            "writes" => {
                let size = request["size"].as_u64().unwrap_or(0) as usize;
                let count = request["count"].as_u64().unwrap();
                let base = request["base"].as_u64().unwrap();
                let target = request["node"]
                    .as_str()
                    .map(|id| id.parse().unwrap())
                    .unwrap_or(store.identity().node_id);
                write_inventory(&store, target, count, size, base, SEED).await;
                json!({"index":store.health().await.unwrap().last_applied})
            }
            "snapshot" => {
                let position = store.health().await.unwrap().last_applied.unwrap();
                store.raft.trigger().snapshot().await.unwrap();
                store
                    .raft
                    .wait(Some(LIMIT))
                    .metrics(
                        |metrics| metrics.purged.is_some_and(|id| id.index >= position),
                        "TLS fixture compaction",
                    )
                    .await
                    .unwrap();
                json!({"index":position,"size":store.health().await.unwrap().snapshot_size_bytes})
            }
            "canonical" => {
                let mut image = snapshot::build(&store.database).await.unwrap();
                let size = image.snapshot.metadata().unwrap().len();
                use std::io::{Read, Seek, SeekFrom};
                image.snapshot.seek(SeekFrom::End(-8)).unwrap();
                let mut checksum = [0; 8];
                image.snapshot.read_exact(&mut checksum).unwrap();
                json!({"size":size,"crc":u64::from_be_bytes(checksum)})
            }
            "shutdown" => {
                store.shutdown().await.unwrap();
                response(json!({"ok":true}));
                return;
            }
            _ => panic!("seed {SEED}: unknown TLS fixture command"),
        };
        response(result);
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn three_tls_processes_fail_over_and_restore_wiped_member() {
    for seed in [11, 12] {
        tls_trial(false, seed).await;
    }
}

#[tokio::test]
#[ignore = "loopback TLS durability and 64 MiB snapshot measurement"]
async fn measure_three_tls_processes() {
    tls_trial(true, SEED).await;
}

async fn tls_trial(measure: bool, crash_seed: u64) {
    let mut fixture = Fixture::new();
    let mut first = fixture.start(0, "bootstrap", None, &[]).await;
    first.ask(json!({"action":"bootstrap"})).await;
    let mut second = fixture
        .start(1, "empty", None, std::slice::from_ref(&first.peer))
        .await;
    let mut third = fixture
        .start(2, "empty", None, std::slice::from_ref(&first.peer))
        .await;
    for (index, learner) in [&mut second, &mut third].into_iter().enumerate() {
        let mut peer = learner.peer.clone();
        if index == 0 {
            // This member accepts no inbound dial from Raft peers. Its
            // outbound channel carries replication in both directions.
            peer.addresses.clear();
        }
        let joined = first.ask(json!({"action":"add","peer":peer})).await;
        learner
            .ask(json!({"action":"wait","index":joined["index"]}))
            .await;
    }
    let last_enrollment = first.ask(json!({"action":"status"})).await;
    for learner in [&mut second, &mut third] {
        learner
            .ask(json!({"action":"wait","index":last_enrollment["applied"]}))
            .await;
    }
    let promoted = first.ask(json!({"action":"promote","voters":fixture.identities.map(|identity| identity.node_id)})).await;
    for learner in [&mut second, &mut third] {
        learner
            .ask(json!({"action":"wait","index":promoted["index"]}))
            .await;
    }
    let initial = first.edit_receipt(1).await;
    let start = Instant::now();
    let count = if measure { 1000 } else { 6 };
    let writes = first
        .ask(json!({"action":"writes","count":count,"base":20}))
        .await;
    for learner in [&mut second, &mut third] {
        learner
            .ask(json!({"action":"wait","index":writes["index"]}))
            .await;
    }
    println!(
        "timing seed {}: {count} writes to three TLS processes {:?}",
        timing_seed(),
        start.elapsed()
    );

    let before_append = crash_seed.is_multiple_of(2);
    let (crash_index, victim) = if before_append {
        (2, &mut third)
    } else {
        (1, &mut second)
    };
    println!("seed {crash_seed}: SIGKILL voter {crash_index}, before append={before_append}");
    victim
        .ask(json!({"action":"parkAppend","before":before_append}))
        .await;
    let (mid_append, ()) = tokio::join!(first.edit_receipt(2), async {
        victim.await_parked_append().await;
        victim.kill().await;
    },);
    let address = victim.peer.addresses[0];
    *victim = fixture
        .start(
            crash_index,
            "open",
            Some(address),
            std::slice::from_ref(&first.peer),
        )
        .await;
    victim
        .ask(json!({"action":"wait","index":mid_append["index"]}))
        .await;

    let begin_election = Instant::now();
    first.kill().await;
    let leader_is_second = tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if second.ask(json!({"action":"status"})).await["leader"] == true {
                break true;
            }
            if third.ask(json!({"action":"status"})).await["leader"] == true {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seed {SEED}: no TLS failover"));
    println!(
        "seed {SEED}: TLS re-election {:?}",
        begin_election.elapsed()
    );
    let (leader, follower) = if leader_is_second {
        (&mut second, &mut third)
    } else {
        (&mut third, &mut second)
    };
    let replay = leader.edit_receipt(1).await;
    assert_eq!(
        initial["outcome"], replay["outcome"],
        "seed {SEED}: TLS receipt"
    );
    let replay = leader.edit_receipt(2).await;
    assert_eq!(
        mid_append["outcome"], replay["outcome"],
        "seed {crash_seed}: killed write receipt"
    );
    if measure {
        // These real mutations build a retained change window over 64 MiB.
        leader.ask(json!({"action":"writes","node":fixture.identities[0].node_id,"count":74,"size":921_600,"base":10_000})).await;
    }
    std::fs::remove_dir_all(fixture.path(0).join("state")).unwrap();
    let old_address = first.peer.addresses[0];
    let wrong = fixture
        .start(
            0,
            "empty",
            Some(old_address),
            std::slice::from_ref(&leader.peer),
        )
        .await;
    assert!(wrong.peer.identity.incarnation == 1, "seed {SEED}");
    leader
        .ask(json!({"action":"oldVoterProbe","peer":wrong.peer}))
        .await;
    wrong.close().await;
    std::fs::remove_dir_all(fixture.path(0).join("state")).unwrap();

    let removed = leader.ask(json!({"action":"promote","voters":[leader.peer.identity.node_id, follower.peer.identity.node_id]})).await;
    follower
        .ask(json!({"action":"wait","index":removed["index"]}))
        .await;
    fixture.reincarnate(0);
    // Add the reachable address before the replacement is listening, then
    // remove the covered log so the new learner must install the snapshot.
    let peer = Peer {
        identity: fixture.identities[0],
        addresses: vec![old_address],
    };
    let joined = leader.ask(json!({"action":"add","peer":peer})).await;
    let compacted = leader.ask(json!({"action":"snapshot"})).await;
    if measure {
        assert!(
            compacted["size"].as_u64().unwrap() > 64 * 1024 * 1024,
            "seed {SEED}: benchmark image is too small"
        );
    }
    let begin_snapshot = Instant::now();
    let mut wiped = fixture
        .start(
            0,
            "empty",
            Some(old_address),
            std::slice::from_ref(&leader.peer),
        )
        .await;
    let caught = wiped
        .ask(json!({"action":"wait","index":compacted["index"]}))
        .await;
    assert_eq!(
        caught["snapshotIndex"], compacted["index"],
        "seed {SEED}: wiped node must use snapshot"
    );
    println!(
        "seed {SEED}: receive and apply {} byte TLS snapshot {:?}",
        caught["snapshotSize"],
        begin_snapshot.elapsed()
    );
    assert!(
        compacted["index"].as_u64() >= joined["index"].as_u64(),
        "seed {SEED}"
    );
    leader.ask(json!({"action":"promote","voters":fixture.identities.map(|identity| identity.node_id)})).await;
    let last = leader.edit_receipt(3).await;
    wiped
        .ask(json!({"action":"wait","index":last["index"]}))
        .await;
    follower
        .ask(json!({"action":"wait","index":last["index"]}))
        .await;
    let canonical = leader.ask(json!({"action":"canonical"})).await;
    assert_eq!(
        wiped.ask(json!({"action":"canonical"})).await,
        canonical,
        "seed {SEED}: restored canonical image"
    );
    assert_eq!(
        follower.ask(json!({"action":"canonical"})).await,
        canonical,
        "seed {SEED}: follower canonical image"
    );
    refuse_foreign_certificates(&fixture, leader).await;
    wiped.close().await;
    second.close().await;
    third.close().await;
}

async fn refuse_foreign_certificates(fixture: &Fixture, leader: &mut Process) {
    use rustls::{pki_types::ServerName, ClientConfig};
    use tokio::{io::AsyncReadExt, net::TcpStream};
    let target = leader.peer.clone();
    let rogue_ca = named_issuer("Untrusted TLS fixture CA");
    let outsider = PeerIdentity {
        node_id: Uuid::from_u128(900),
        ..target.identity
    };
    // An untrusted leaf fails the handshake, so the target answers with a
    // fatal alert, or the client's write meets the reset that follows it.
    // The other two complete it: the installation check or, for the last
    // leaf, only membership refuses them, and the target closes the
    // connection without a reply.
    let unknown_issuer: &[io::ErrorKind] = &[
        io::ErrorKind::InvalidData,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::BrokenPipe,
    ];
    let closed: &[io::ErrorKind] = &[
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::BrokenPipe,
    ];
    let rejected_before = leader
        .ask(json!({"action":"unknownIssuerRejections"}))
        .await;
    for (label, ca, identity, expected) in [
        ("untrusted authority", &rogue_ca, outsider, unknown_issuer),
        (
            "other installation",
            &fixture.issuer,
            PeerIdentity {
                installation_id: Uuid::from_u128(901),
                ..outsider
            },
            closed,
        ),
        ("not a member", &fixture.issuer, outsider, closed),
    ] {
        let (leaf, key) = certificate(ca, identity);
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots(fixture.issuer.der().clone()))
                .with_client_auth_cert(vec![leaf], key)
                .unwrap();
        config.alpn_protocols = vec![crate::format::ALPN.to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let result = tokio::time::timeout(TEST_TIMEOUT, async {
            let socket = TcpStream::connect(target.addresses[0]).await.unwrap();
            let name = ServerName::try_from(target.identity.certificate_dns_name()).unwrap();
            let mut connection = connector.connect(name, socket).await?;
            let frame =
                wire::Envelope::encode_request(1, identity, target.identity, Request::Barrier)?;
            connection.write_u32(frame.len() as u32).await?;
            connection.write_all(&frame).await?;
            connection.flush().await?;
            connection.read_u32().await
        })
        .await
        .unwrap_or_else(|_| panic!("seed {SEED}: {label}: foreign peer was not closed"));
        assert!(
            matches!(&result, Err(error) if expected.contains(&error.kind())),
            "seed {SEED}: {label}: expected one of {expected:?}, got {result:?}"
        );
        if label == "untrusted authority" {
            let rejected_after = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let count = leader
                        .ask(json!({"action":"unknownIssuerRejections"}))
                        .await;
                    if count != rejected_before {
                        break count;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("seed {SEED}: the server did not reject the probe's certificate issuer")
            });
            assert_eq!(
                rejected_after,
                json!(rejected_before.as_u64().unwrap() + 1),
                "seed {SEED}: the server did not reject the probe's certificate issuer"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn learner_intent_refuses_reissued_ca_and_duplicate_leaf_keys() {
    use canaveral_domain::PublicControlCa;
    let fixture = Fixture::new();
    let [first, second, _] = fixture.identities;
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let authority = |serial| {
        let mut params = CertificateParams::default();
        params.serial_number = Some(rcgen::SerialNumber::from(serial));
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        PublicControlCa::from_der(params.self_signed(&ca_key).unwrap().der()).unwrap()
    };
    let original = authority(71_u64);
    let reissued = authority(72_u64);
    assert_ne!(original, reissued);
    let other_ca = control_ca(5);
    let leaf_pin = || rcgen::PublicKeyData::subject_public_key_info(&KeyPair::generate().unwrap());
    let pin = leaf_pin();
    let network = MemoryNetwork::new(SEED, Arc::new(TokioClock));
    let mut options = ReplicationOptions::new(network.attach(first).unwrap());
    options.bootstrap_ca = Some(original);
    options.bootstrap_leaf_spki = Some(pin.clone());
    let directory = fixture.directory.path().join("store");
    std::fs::create_dir(&directory).unwrap();
    let store =
        SqliteStore::create_replicated(directory.join("store.db"), OpenOptions::default(), options)
            .await
            .unwrap();
    bootstrap(&store).await;
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let grant = |ca, leaf_spki| MembershipIntent {
        operation_id: Uuid::from_u128(101),
        expected_revision: revision,
        change: MembershipChange::AddLearner {
            peer: Peer {
                identity: second,
                addresses: Vec::new(),
            },
            ca,
            endpoints: Vec::new(),
            leaf_spki: Some(leaf_spki),
        },
    };
    for intent in [grant(reissued, leaf_pin()), grant(other_ca.clone(), pin)] {
        assert_eq!(
            store.prepare_membership(intent).await,
            Err(MembershipError::InvalidConfiguration)
        );
        assert!(store.view().await.unwrap().pending.is_none());
    }
    assert!(store
        .prepare_membership(grant(other_ca, leaf_pin()))
        .await
        .is_ok());
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn empty_learner_uses_the_admitted_issuers_and_voter_pins() {
    let fixture = Fixture::new();
    let [voter, learner, other] = fixture.identities;
    let (leaf, key) = certificate(&fixture.issuer, learner);
    let listener = TlsTransport::bind_enrolled(
        "127.0.0.1:0".parse().unwrap(),
        roots(fixture.issuer.der().clone()),
        leaf,
        key,
        EnrolledPeers::new(),
    )
    .await
    .unwrap();
    let (leaf, key) = certificate(&fixture.issuer, voter);
    let (_, parsed) = x509_parser::parse_x509_certificate(&leaf).unwrap();
    let pin = parsed.public_key().raw.to_vec();
    let issuer = canaveral_domain::PublicControlCa::from_der(fixture.issuer.der()).unwrap();
    let authorities = [(voter.node_id, issuer)].into_iter().collect();
    let peer = |identity| Peer {
        identity,
        addresses: Vec::new(),
    };
    let mut admission = Configuration {
        revision: Some(Revision {
            index: 4,
            term: 1,
            leader: voter.node_id,
        }),
        voter_sets: vec![BTreeSet::from([voter.node_id])],
        learners: [(learner.node_id, peer(other))].into_iter().collect(),
        peers: [(voter.node_id, peer(voter))].into_iter().collect(),
        leaf_pins: [(voter.node_id, pin.clone())].into_iter().collect(),
        alternate_leaf_pins: Default::default(),
        endpoints: Default::default(),
        api_endpoints: Default::default(),
    };
    assert!(listener.pin_seed_issuers(&admission, &authorities).is_err());
    admission.learners.insert(learner.node_id, peer(learner));
    admission.leaf_pins.clear();
    assert!(listener.pin_seed_issuers(&admission, &authorities).is_err());
    admission.leaf_pins.insert(voter.node_id, pin);
    listener.pin_seed_issuers(&admission, &authorities).unwrap();
    assert!(listener.pin_seed_issuers(&admission, &authorities).is_err());
    let connector = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(fixture.issuer.der().clone()),
        vec![leaf],
        key,
    )
    .await
    .unwrap();
    let destination = Peer {
        identity: learner,
        addresses: vec![listener.local_addr().unwrap()],
    };
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(listener.accept(), connector.open(&destination))
    })
    .await
    .unwrap();
    assert_eq!(inbound.unwrap().peer, voter);
    assert_eq!(outbound.unwrap().peer, learner);
}

#[tokio::test]
async fn trust_bundle_replacement_disconnects_removed_authority() {
    let seed = 193;
    let a = issuer();
    let b = issuer();
    let identity = |node| PeerIdentity {
        installation_id: Uuid::from_u128(193),
        node_id: Uuid::from_u128(node),
        epoch: 1,
        incarnation: 1,
    };
    let (a_leaf, a_key) = certificate(&a, identity(1));
    let (b_leaf, b_key) = certificate(&b, identity(2));
    let mut bundle = roots(a.der().clone());
    bundle.add(b.der().clone()).unwrap();
    let first = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        bundle.clone(),
        vec![a_leaf],
        a_key,
    )
    .await
    .unwrap();
    let second = TlsTransport::bind("127.0.0.1:0".parse().unwrap(), bundle, vec![b_leaf], b_key)
        .await
        .unwrap();
    let peer = Peer {
        identity: first.identity(),
        addresses: vec![first.local_addr().unwrap()],
    };
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(first.accept(), second.open(&peer))
    })
    .await
    .unwrap();
    let mut inbound = inbound.unwrap();
    let mut outbound = outbound.unwrap();
    outbound.send.send(vec![1]).await.unwrap();
    assert_eq!(inbound.receive.receive().await.unwrap(), [1], "seed {seed}");
    first.replace_trust_roots(roots(a.der().clone())).unwrap();
    assert_eq!(
        inbound.receive.receive().await.unwrap_err().to_string(),
        REFUSED,
        "seed {seed}: open session survived CA removal"
    );
    let (inbound, _) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(first.accept(), second.open(&peer))
    })
    .await
    .unwrap();
    assert_eq!(
        inbound.err().unwrap().to_string(),
        REFUSED,
        "seed {seed}: removed CA reconnected"
    );
}

#[tokio::test]
async fn open_channel_closes_when_a_certificate_expires() {
    let seed = 199;
    let ca = issuer();
    let identity = |node| PeerIdentity {
        installation_id: Uuid::from_u128(199),
        node_id: Uuid::from_u128(node),
        epoch: 1,
        incarnation: 1,
    };
    // Certificate validity has whole seconds; leave at least two for the
    // handshake and the first frames.
    let expiry = (SystemTime::now() + Duration::from_secs(3))
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expires = UNIX_EPOCH + Duration::from_secs(expiry);
    let (lasting, lasting_key) = certificate(&ca, identity(1));
    let (short, short_key) = certificate_until(&ca, identity(2), Some(expiry));
    let address = "127.0.0.1:0".parse().unwrap();
    let first = TlsTransport::bind(address, roots(ca.der().clone()), vec![lasting], lasting_key)
        .await
        .unwrap();
    let second = TlsTransport::bind(address, roots(ca.der().clone()), vec![short], short_key)
        .await
        .unwrap();
    let peer = Peer {
        identity: first.identity(),
        addresses: vec![first.local_addr().unwrap()],
    };
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(first.accept(), second.open(&peer))
    })
    .await
    .unwrap();
    let mut inbound = inbound.unwrap();
    let mut outbound = outbound.unwrap();
    outbound.send.send(vec![1]).await.unwrap();
    assert_eq!(inbound.receive.receive().await.unwrap(), [1], "seed {seed}");
    inbound.send.send(vec![2]).await.unwrap();
    assert_eq!(
        outbound.receive.receive().await.unwrap(),
        [2],
        "seed {seed}"
    );
    // The trust bundle stays the same and both ends wait for a frame: the
    // first closes when the peer's certificate expires, the second when its
    // own does.
    let (from_second, from_first) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(inbound.receive.receive(), outbound.receive.receive())
    })
    .await
    .unwrap_or_else(|_| panic!("seed {seed}: an open channel outlived its certificate"));
    assert!(
        SystemTime::now() + Duration::from_millis(50) >= expires,
        "seed {seed}: channel closed before the certificate expired"
    );
    for (label, result) in [("first", from_second), ("second", from_first)] {
        assert_eq!(
            result.unwrap_err().to_string(),
            REFUSED,
            "seed {seed}: {label} end received after expiry"
        );
    }
    for (label, send) in [("first", &mut inbound.send), ("second", &mut outbound.send)] {
        assert_eq!(
            send.send(vec![3]).await.unwrap_err().to_string(),
            REFUSED,
            "seed {seed}: {label} end sent after expiry"
        );
    }
}

#[tokio::test]
async fn frames_in_flight_end_when_a_certificate_expires() {
    use rustls::{pki_types::ServerName, ClientConfig};
    use tokio::net::TcpStream;
    let seed = 211;
    let ca = issuer();
    let identity = |node| PeerIdentity {
        installation_id: Uuid::from_u128(211),
        node_id: Uuid::from_u128(node),
        epoch: 1,
        incarnation: 1,
    };
    let expiry = (SystemTime::now() + Duration::from_secs(3))
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expires = UNIX_EPOCH + Duration::from_secs(expiry);
    let (leaf, key) = certificate(&ca, identity(1));
    let server = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(ca.der().clone()),
        vec![leaf],
        key,
    )
    .await
    .unwrap();
    // The peer is a raw TLS client with a short certificate. It starts a
    // frame and then neither finishes it nor reads.
    let (short, short_key) = certificate_until(&ca, identity(2), Some(expiry));
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots(ca.der().clone()))
            .with_client_auth_cert(vec![short], short_key)
            .unwrap();
    config.alpn_protocols = vec![crate::format::ALPN.to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let address = server.local_addr().unwrap();
    let name = ServerName::try_from(identity(1).certificate_dns_name()).unwrap();
    let (inbound, peer) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(server.accept(), async {
            let socket = TcpStream::connect(address).await?;
            connector.connect(name, socket).await
        })
    })
    .await
    .unwrap();
    let mut inbound = inbound.unwrap();
    let mut peer = peer.unwrap();
    peer.write_u8(0).await.unwrap();
    peer.flush().await.unwrap();
    // The receive holds the first byte of a frame, and the sends fill the
    // socket buffers until a write is in flight. Both must end at expiry,
    // well before the 15-second frame deadline.
    let receive = inbound.receive.receive();
    let send = async {
        loop {
            if let Err(error) = inbound.send.send(vec![0; MAX_FRAME_BYTES]).await {
                return error;
            }
        }
    };
    let (received, sent) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(receive, send)
    })
    .await
    .unwrap_or_else(|_| panic!("seed {seed}: a frame in flight outlived the certificate"));
    assert!(
        SystemTime::now() + Duration::from_millis(50) >= expires,
        "seed {seed}: channel closed before the certificate expired"
    );
    assert_eq!(
        received.unwrap_err().to_string(),
        REFUSED,
        "seed {seed}: partial frame received after expiry"
    );
    assert_eq!(
        sent.to_string(),
        REFUSED,
        "seed {seed}: write in flight after expiry"
    );
    drop(peer);
}

#[tokio::test]
async fn stalled_tls_handshake_leaves_capacity_for_a_valid_peer() {
    use tokio::net::TcpStream;
    let seed = 197;
    let ca = issuer();
    let identity = |node| PeerIdentity {
        installation_id: Uuid::from_u128(197),
        node_id: Uuid::from_u128(node),
        epoch: 1,
        incarnation: 1,
    };
    let (leaf, key) = certificate(&ca, identity(1));
    let address = "127.0.0.1:0".parse().unwrap();
    let mut server = TlsTransport::bind(address, roots(ca.der().clone()), vec![leaf], key)
        .await
        .unwrap();
    // Keep the silent connection in its worker throughout the valid peer's dial.
    server.handshake_timeout = TEST_TIMEOUT * 2;
    let server = Arc::new(server);
    let endpoint = server.local_addr().unwrap();
    let (leaf, key) = certificate(&ca, identity(2));
    let client = TlsTransport::bind(address, roots(ca.der().clone()), vec![leaf], key)
        .await
        .unwrap();
    let mut options = ReplicationOptions::new(server.clone());
    options.seed_peers = vec![Peer {
        identity: client.identity(),
        addresses: Vec::new(),
    }];
    let temp = tempfile::tempdir().unwrap();
    let marker = StoreMarker {
        installation_id: identity(1).installation_id,
        node_id: identity(1).node_id,
        epoch: 1,
    };
    let store =
        SqliteStore::create_replicated_learner(temp.path().join("store.db"), marker, options)
            .await
            .unwrap();
    let _stalled = TcpStream::connect(endpoint).await.unwrap();
    tokio::time::timeout(TEST_TIMEOUT, async {
        while server.active_handshakes() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("silent connection did not reach the TLS handshake");
    let target = Peer {
        identity: identity(1),
        addresses: vec![endpoint],
    };
    let mut channel = tokio::time::timeout(TEST_TIMEOUT, client.open(&target))
        .await
        .unwrap_or_else(|_| panic!("seed {seed}: a stalled connection monopolized accept"))
        .unwrap();
    let probe =
        wire::Envelope::encode_request(1, client.identity(), target.identity, Request::Progress)
            .unwrap();
    channel.send.send(probe).await.unwrap();
    let reply = tokio::time::timeout(TEST_TIMEOUT, channel.receive.receive())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            wire::Envelope::parse(&reply).unwrap().response(&reply),
            Ok(Response::Refused)
        ),
        "seed {seed}"
    );
    assert_eq!(server.active_handshakes(), 1, "silent handshake ended");
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn tls_accept_times_out_a_silent_socket_after_waiting_idle() {
    use tokio::{io::AsyncReadExt, net::TcpStream, time};

    let ca = issuer();
    let identity = PeerIdentity {
        installation_id: Uuid::from_u128(223),
        node_id: Uuid::from_u128(1),
        epoch: 1,
        incarnation: 1,
    };
    let (leaf, key) = certificate(&ca, identity);
    let server = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(ca.der().clone()),
        vec![leaf],
        key,
    )
    .await
    .unwrap();
    let endpoint = server.local_addr().unwrap();
    let (accepted, ()) = time::timeout(TEST_TIMEOUT, async {
        tokio::join!(server.accept(), async {
            // Advance the idle wait without letting paused time skip over TCP I/O.
            time::pause();
            time::advance(DIAL_TIMEOUT * 2).await;
            time::resume();
            let mut stalled = TcpStream::connect(endpoint).await.unwrap();
            let started = time::Instant::now();
            while server.active_handshakes() == 0 {
                time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(
                stalled.try_read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            time::pause();
            time::advance(DIAL_TIMEOUT).await;
            time::resume();
            assert_eq!(stalled.read(&mut [0]).await.unwrap(), 0);
            assert!(started.elapsed() >= DIAL_TIMEOUT);
        })
    })
    .await
    .expect("silent TLS handshake was not closed");
    assert!(matches!(accepted, Err(error) if error.kind() == io::ErrorKind::TimedOut));
}

#[tokio::test]
async fn control_membership_sigkill_preserves_atomic_trust() {
    for point in ["joint-flush", "joint-commit", "before-final", "after-final"] {
        println!("seed {SEED}: control membership crash at {point}");
        let fixture = Fixture::new();
        std::fs::write(fixture.directory.path().join("managed"), []).unwrap();
        let mut leader = fixture.start(0, "bootstrap", None, &[]).await;
        leader.ask(json!({"action":"bootstrap"})).await;
        let mut victim = fixture
            .start(1, "empty", None, std::slice::from_ref(&leader.peer))
            .await;
        let mut third = fixture
            .start(2, "empty", None, std::slice::from_ref(&leader.peer))
            .await;
        for (index, learner) in [&mut victim, &mut third].into_iter().enumerate() {
            let joined = leader
                .ask(json!({"action":"add", "peer":learner.peer, "ca":index + 1}))
                .await;
            learner
                .ask(json!({"action":"wait","index":joined["index"]}))
                .await;
        }
        let current = leader.ask(json!({"action":"status"})).await;
        victim
            .ask(json!({"action":"wait","index":current["applied"]}))
            .await;
        let promoted = leader
            .ask(json!({"action":"promote","voters":fixture.identities.map(|id| id.node_id)}))
            .await;
        victim
            .ask(json!({"action":"wait","index":promoted["index"]}))
            .await;
        third
            .ask(json!({"action":"wait","index":promoted["index"]}))
            .await;
        let revision = leader.ask(json!({"action":"revision"})).await;
        let intent = MembershipIntent {
            operation_id: Uuid::from_u128(500),
            expected_revision: serde_json::from_value(revision["revision"].clone()).unwrap(),
            change: MembershipChange::Transition {
                voters: BTreeSet::from([
                    fixture.identities[0].node_id,
                    fixture.identities[1].node_id,
                ]),
                departing: [(fixture.identities[2].node_id, DepartingVoter::Remove)]
                    .into_iter()
                    .collect(),
            },
        };
        let prepared = leader
            .ask(json!({"action":"prepareControl","intent":intent}))
            .await;
        // The joint-flush crash can preempt this follower's apply worker.
        // Establish the pending intent before arming the crash point.
        victim
            .ask(json!({"action":"wait","index":prepared["position"]["index"]}))
            .await;
        victim
            .ask(json!({"action":"parkControl","point":point}))
            .await;
        leader.send(&json!({"action":"applyControl","operation":intent.operation_id,"revision":intent.expected_revision})).await;
        victim.await_parked_append().await;
        victim.kill().await;
        {
            let path = fixture.path(1).join("state/store.db");
            let db = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let config: crate::raft::Membership =
                crate::database::raft_state(&db, crate::raft::MEMBERSHIP)
                    .unwrap()
                    .unwrap();
            let applied = crate::raft::last_applied(&db).unwrap().unwrap();
            let tail = crate::raft::durable_tail(&db).unwrap().unwrap();
            let state = control_state(&db).unwrap();
            let evidence = &state.evidence.last_key_value().unwrap().1;
            assert_eq!(
                evidence.position.index,
                config.log_id().unwrap().index,
                "{point}"
            );
            let removed = fixture.identities[2].node_id;
            let finished = point == "after-final";
            assert_eq!(config.get_node(&removed).is_none(), finished, "{point}");
            let rows = crate::records::Rows::new(&db, None);
            assert_eq!(
                canaveral_domain::Reader::get(
                    &rows,
                    &canaveral_domain::RecordKey::AssignmentNode(removed)
                )
                .unwrap()
                .is_some(),
                finished,
                "{point}",
            );
            assert_eq!(
                !evidence.trust_bundle.contains_key(&removed),
                finished,
                "{point}"
            );
            assert_eq!(
                state
                    .receipts
                    .values()
                    .any(|(_, _, receipt)| receipt.operation_id == intent.operation_id),
                finished,
                "{point}"
            );
            assert_eq!(state.pending.is_none(), finished, "{point}");
            if matches!(point, "joint-flush" | "before-final") {
                assert!(applied.index < tail.index, "{point}");
                assert!(!state.evidence.contains_key(&tail.index), "{point}");
            }
        }
        let address = victim.peer.addresses[0];
        let mut victim = fixture
            .start(1, "open", Some(address), std::slice::from_ref(&leader.peer))
            .await;
        let result = next_response(&mut leader.output).await;
        let receipt = if result["error"].is_null() {
            result["receipt"].clone()
        } else {
            // The first caller can time out while the joint step is durable.
            // Retrying on the same operation converges from the current revision.
            tokio::time::timeout(TEST_TIMEOUT, async {
                loop {
                    let now = leader.ask(json!({"action":"revision"})).await;
                    leader.send(&json!({"action":"applyControl","operation":intent.operation_id,"revision":now["revision"]})).await;
                    let retried = next_response(&mut leader.output).await;
                    if retried["error"].is_null() {
                        break retried["receipt"].clone();
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }).await.unwrap_or_else(|_| panic!("seed {SEED}: {point} did not resume"))
        };
        victim
            .ask(json!({"action":"wait","index":receipt["position"]["index"]}))
            .await;
        leader.close().await;
        victim.close().await;
        third.close().await;
    }
}

#[tokio::test]
async fn obsolete_alpn_is_refused_as_a_version_mismatch() {
    use rustls::{pki_types::ServerName, server::WebPkiClientVerifier, ClientConfig, ServerConfig};
    let fixture = Fixture::new();
    let ca = roots(fixture.issuer.der().clone());
    let own = fixture.identities[0];
    let (leaf, key) = certificate(&fixture.issuer, own);
    let listener = TlsTransport::bind("127.0.0.1:0".parse().unwrap(), ca.clone(), vec![leaf], key)
        .await
        .unwrap();
    for alpn in [
        b"canaveral-store/1".as_slice(),
        b"canaveral-store/2",
        b"canaveral-store/3",
        b"canaveral-store/4",
        b"canaveral-store/5",
        b"canaveral-store/6",
        b"canaveral-store/7",
        b"canaveral-store/8",
        b"canaveral-store/9",
        b"canaveral-store/10",
        b"canaveral-store/11",
        b"canaveral-store/12",
        b"canaveral-store/13",
        b"canaveral-store/14",
        b"canaveral-store/15",
        b"canaveral-store/16",
        b"canaveral-store/17",
        b"canaveral-store/18",
        b"canaveral-store/19",
        b"canaveral-store/20",
        b"canaveral-store/21",
        b"canaveral-store/22",
        b"canaveral-store/23",
        b"canaveral-store/24",
        b"canaveral-store/25",
        b"canaveral-store/26",
        b"canaveral-store/27",
        b"canaveral-store/28",
        b"canaveral-store/29",
    ] {
        let (leaf, key) = certificate(&fixture.issuer, fixture.identities[1]);
        let mut old =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(ca.clone())
                .with_client_auth_cert(vec![leaf], key)
                .unwrap();
        old.alpn_protocols = vec![alpn.to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(old));
        let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
            let socket = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let name = ServerName::try_from(own.certificate_dns_name()).unwrap();
            tokio::join!(listener.accept(), connector.connect(name, socket))
        })
        .await
        .unwrap();
        let refusal = inbound.err().unwrap();
        assert_eq!(refusal.kind(), io::ErrorKind::Unsupported);
        assert_eq!(
            refusal.to_string(),
            "incompatible replication protocol version"
        );
        let refusal = outbound.err().unwrap();
        assert!(matches!(
            refusal
                .get_ref()
                .and_then(|error| error.downcast_ref::<rustls::Error>()),
            Some(rustls::Error::AlertReceived(
                rustls::AlertDescription::NoApplicationProtocol
            ))
        ));
    }

    // Both predecessor layouts advertised /13 on their listening sockets.
    let (leaf, key) = certificate(&fixture.issuer, own);
    let mut old =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(
                WebPkiClientVerifier::builder(Arc::new(ca.clone()))
                    .build()
                    .unwrap(),
            )
            .with_single_cert(vec![leaf], key)
            .unwrap();
    old.alpn_protocols = vec![b"canaveral-store/13".to_vec()];
    let old = tokio_rustls::TlsAcceptor::from(Arc::new(old));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = Peer {
        identity: own,
        addresses: vec![socket.local_addr().unwrap()],
    };
    let (leaf, key) = certificate(&fixture.issuer, fixture.identities[1]);
    let connector = TlsTransport::bind("127.0.0.1:0".parse().unwrap(), ca, vec![leaf], key)
        .await
        .unwrap();
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(
            async { old.accept(socket.accept().await.unwrap().0).await },
            connector.open(&peer)
        )
    })
    .await
    .unwrap();
    assert!(inbound.is_err());
    let refusal = outbound.err().unwrap();
    assert_eq!(refusal.kind(), io::ErrorKind::Unsupported);
    assert_eq!(
        refusal.to_string(),
        "incompatible replication protocol version"
    );
}

#[tokio::test]
async fn transport_takes_over_a_reserved_listener() {
    let fixture = Fixture::new();
    let [first_id, second_id, _] = fixture.identities;
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = reserved.local_addr().unwrap();
    reserved.set_nonblocking(true).unwrap();
    let reserved = tokio::net::TcpListener::from_std(reserved).unwrap();
    let (leaf, key) = certificate(&fixture.issuer, first_id);
    let first = TlsTransport::from_listener(
        reserved,
        roots(fixture.issuer.der().clone()),
        vec![leaf],
        key,
    )
    .unwrap();
    assert_eq!(first.local_addr().unwrap(), address);
    let (leaf, key) = certificate(&fixture.issuer, second_id);
    let second = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(fixture.issuer.der().clone()),
        vec![leaf],
        key,
    )
    .await
    .unwrap();
    let destination = Peer {
        identity: first_id,
        addresses: vec![address],
    };
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(first.accept(), second.open(&destination))
    })
    .await
    .unwrap();
    assert_eq!(inbound.unwrap().peer, second_id);
    assert_eq!(outbound.unwrap().peer, first_id);
}

#[tokio::test]
async fn first_leaf_pin_cannot_disable_a_running_tls_voter() {
    let fixture = Fixture::new();
    let identity = fixture.identities[0];
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(
        params,
        KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap(),
    )
    .unwrap();
    let (leaf, key) = certificate(&ca, identity);
    let transport = Arc::new(
        TlsTransport::bind(
            "127.0.0.1:0".parse().unwrap(),
            roots(ca.der().clone()),
            vec![leaf],
            key,
        )
        .await
        .unwrap(),
    );
    let mut options = ReplicationOptions::new(transport.clone());
    options.advertised_addresses = vec![transport.local_addr().unwrap()];
    options.gate = Arc::new(TestGate::default());
    options.bootstrap_ca = Some(canaveral_domain::PublicControlCa::from_der(ca.der()).unwrap());
    let directory = fixture.directory.path().join("first-pin");
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("state.db");
    let store = SqliteStore::create_replicated(&path, OpenOptions::default(), options)
        .await
        .unwrap();
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let wrong = rcgen::PublicKeyData::subject_public_key_info(&KeyPair::generate().unwrap());
    assert_ne!(transport.active_leaf_pin().unwrap(), wrong);
    let change = MembershipIntent {
        operation_id: Uuid::from_u128(9_200),
        expected_revision: revision,
        change: MembershipChange::UpdateEndpoints {
            identity,
            endpoints: ControlEndpoints::default(),
            leaf_spki: Some(wrong),
        },
    };
    let prepared = store.prepare_membership(change.clone()).await;
    if prepared.is_ok() {
        let result = store.apply_membership(change.operation_id, revision).await;
        assert!(
            store.health().await.unwrap().raft_running,
            "committing a first unserved pin stopped the TLS voter: {result:?}"
        );
    }
    assert_eq!(prepared, Err(MembershipError::InvalidConfiguration));
    assert!(store.view().await.unwrap().pending.is_none());
    assert_eq!(
        store.view().await.unwrap().committed.revision,
        Some(revision)
    );
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn enrolled_transport_rejects_a_trusted_ca_forgery_and_cuts_removed_pins() {
    let ca = issuer();
    let identity = |node| PeerIdentity {
        installation_id: Uuid::from_u128(194),
        node_id: Uuid::from_u128(node),
        epoch: 1,
        incarnation: 1,
    };
    let (a_leaf, a_key) = certificate(&ca, identity(1));
    let (b_leaf, b_key) = certificate(&ca, identity(2));
    let (forged_leaf, forged_key) = certificate(&ca, identity(2));
    let (_, parsed) = x509_parser::parse_x509_certificate(&b_leaf).unwrap();
    let enrolled = [(identity(2), parsed.public_key().raw.to_vec())]
        .into_iter()
        .collect();
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = reserved.local_addr().unwrap();
    reserved.set_nonblocking(true).unwrap();
    let reserved = tokio::net::TcpListener::from_std(reserved).unwrap();
    let first = TlsTransport::from_enrolled_listener(
        reserved,
        roots(ca.der().clone()),
        a_leaf.clone(),
        a_key.clone_key(),
        enrolled,
    )
    .unwrap();
    assert_eq!(first.local_addr().unwrap(), address);
    let forged = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(ca.der().clone()),
        vec![forged_leaf],
        forged_key,
    )
    .await
    .unwrap();
    let legitimate = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(ca.der().clone()),
        vec![b_leaf],
        b_key,
    )
    .await
    .unwrap();
    let peer = Peer {
        identity: first.identity(),
        addresses: vec![first.local_addr().unwrap()],
    };
    let (inbound, _) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(first.accept(), forged.open(&peer))
    })
    .await
    .unwrap();
    assert_eq!(inbound.err().unwrap().to_string(), REFUSED);
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(first.accept(), legitimate.open(&peer))
    })
    .await
    .unwrap();
    let mut inbound = inbound.unwrap();
    let mut outbound = outbound.unwrap();
    outbound.send.send(vec![1]).await.unwrap();
    assert_eq!(inbound.receive.receive().await.unwrap(), [1]);

    first
        .replace_enrolment(roots(ca.der().clone()), a_leaf, a_key, EnrolledPeers::new())
        .unwrap();
    assert_eq!(
        inbound.receive.receive().await.unwrap_err().to_string(),
        REFUSED
    );
    let (inbound, _) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(first.accept(), legitimate.open(&peer))
    })
    .await
    .unwrap();
    assert_eq!(inbound.err().unwrap().to_string(), REFUSED);
}

#[tokio::test]
async fn enrolled_transport_rejects_the_right_pin_signed_by_the_wrong_member_ca() {
    let own_ca = issuer();
    let peer_ca = issuer();
    let first_id = PeerIdentity {
        installation_id: Uuid::from_u128(197),
        node_id: Uuid::from_u128(1),
        incarnation: 1,
        epoch: 1,
    };
    let second_id = PeerIdentity {
        node_id: Uuid::from_u128(2),
        ..first_id
    };
    let (own_leaf, own_key) = certificate(&own_ca, first_id);
    // The pinned key is correct. Its leaf was signed by a different member.
    let (wrong_leaf, wrong_key) = certificate(&own_ca, second_id);
    let (_, parsed) = x509_parser::parse_x509_certificate(&wrong_leaf).unwrap();
    let enrolled = [(second_id, parsed.public_key().raw.to_vec())]
        .into_iter()
        .collect();
    let listener = TlsTransport::bind_enrolled(
        "127.0.0.1:0".parse().unwrap(),
        roots(own_ca.der().clone()),
        own_leaf,
        own_key,
        enrolled,
    )
    .await
    .unwrap();
    let issuer_records = [
        (
            first_id.node_id,
            (
                first_id,
                canaveral_domain::PublicControlCa::from_der(own_ca.der()).unwrap(),
            ),
        ),
        (
            second_id.node_id,
            (
                second_id,
                canaveral_domain::PublicControlCa::from_der(peer_ca.der()).unwrap(),
            ),
        ),
    ]
    .into_iter()
    .collect();
    let mut trust = AppliedTrust {
        revision: None,
        issuers: issuer_records,
        pending_learner: None,
        endpoints: Default::default(),
        leaf_pins: Default::default(),
        alternate_leaf_pins: Default::default(),
        staged_key: None,
    };
    listener.apply_trust(&trust).unwrap();
    let wrong = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(own_ca.der().clone()),
        vec![wrong_leaf],
        wrong_key,
    )
    .await
    .unwrap();
    let destination = Peer {
        identity: first_id,
        addresses: vec![listener.local_addr().unwrap()],
    };
    let (inbound, _) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(listener.accept(), wrong.open(&destination))
    })
    .await
    .unwrap();
    assert_eq!(inbound.err().unwrap().to_string(), REFUSED);
    let (correct, correct_key) = certificate(&peer_ca, second_id);
    let (_, parsed) = x509_parser::parse_x509_certificate(&correct).unwrap();
    trust
        .leaf_pins
        .insert(second_id.node_id, parsed.public_key().raw.to_vec());
    listener.apply_trust(&trust).unwrap();
    let legitimate = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(own_ca.der().clone()),
        vec![correct],
        correct_key,
    )
    .await
    .unwrap();
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(listener.accept(), legitimate.open(&destination))
    })
    .await
    .unwrap();
    let mut inbound = inbound.unwrap();
    let _outbound = outbound.unwrap();
    let (rotated, rotated_key) = certificate(&peer_ca, second_id);
    let (_, parsed) = x509_parser::parse_x509_certificate(&rotated).unwrap();
    trust
        .leaf_pins
        .insert(second_id.node_id, parsed.public_key().raw.to_vec());
    listener.apply_trust(&trust).unwrap();
    assert_eq!(
        inbound.receive.receive().await.unwrap_err().to_string(),
        REFUSED
    );
    let replacement = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        roots(own_ca.der().clone()),
        vec![rotated],
        rotated_key,
    )
    .await
    .unwrap();
    let (inbound, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(listener.accept(), replacement.open(&destination))
    })
    .await
    .unwrap();
    assert!(inbound.is_ok() && outbound.is_ok());
}

#[tokio::test]
async fn enrolled_tls_accepts_only_the_primary_and_unretired_alternate_keys() {
    let own_ca = issuer();
    let peer_ca = issuer();
    let own = PeerIdentity {
        installation_id: Uuid::from_u128(9250),
        node_id: Uuid::from_u128(1),
        incarnation: 1,
        epoch: 1,
    };
    let remote = PeerIdentity {
        node_id: Uuid::from_u128(2),
        ..own
    };
    let (own_leaf, own_key) = certificate(&own_ca, own);
    let (old_leaf, old_key) = certificate(&peer_ca, remote);
    let (new_leaf, new_key) = certificate(&peer_ca, remote);
    let (third_leaf, third_key) = certificate(&peer_ca, remote);
    let pin = |leaf: &CertificateDer<'_>| {
        x509_parser::parse_x509_certificate(leaf)
            .unwrap()
            .1
            .public_key()
            .raw
            .to_vec()
    };
    let old = pin(&old_leaf);
    let new = pin(&new_leaf);
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let receiver = TlsTransport::bind_enrolled(
        addr,
        roots(own_ca.der().clone()),
        own_leaf,
        own_key,
        EnrolledPeers::from([(remote, old.clone())]),
    )
    .await
    .unwrap();
    let old_sender = TlsTransport::bind(addr, roots(own_ca.der().clone()), vec![old_leaf], old_key)
        .await
        .unwrap();
    let new_sender = TlsTransport::bind(addr, roots(own_ca.der().clone()), vec![new_leaf], new_key)
        .await
        .unwrap();
    let third_sender = TlsTransport::bind(
        addr,
        roots(own_ca.der().clone()),
        vec![third_leaf],
        third_key,
    )
    .await
    .unwrap();
    let mut trust = AppliedTrust {
        revision: None,
        issuers: [(own, &own_ca), (remote, &peer_ca)]
            .into_iter()
            .map(|(identity, ca)| {
                (
                    identity.node_id,
                    (
                        identity,
                        canaveral_domain::PublicControlCa::from_der(ca.der()).unwrap(),
                    ),
                )
            })
            .collect(),
        pending_learner: None,
        endpoints: Default::default(),
        leaf_pins: [(remote.node_id, new)].into_iter().collect(),
        alternate_leaf_pins: [(remote.node_id, old)].into_iter().collect(),
        staged_key: None,
    };
    let receiver_peer = Peer {
        identity: own,
        addresses: vec![receiver.local_addr().unwrap()],
    };
    receiver.apply_trust(&trust).unwrap();
    for (sender, allowed) in [
        (&old_sender, true),
        (&new_sender, true),
        (&third_sender, false),
    ] {
        let (inbound, _) = tokio::time::timeout(TEST_TIMEOUT, async {
            tokio::join!(receiver.accept(), sender.open(&receiver_peer))
        })
        .await
        .unwrap();
        assert_eq!(inbound.is_ok(), allowed);
    }

    // Install the trust projection of RetireLeafPin and check both directions.
    trust.alternate_leaf_pins.clear();
    receiver.apply_trust(&trust).unwrap();
    let old_peer = Peer {
        identity: remote,
        addresses: vec![old_sender.local_addr().unwrap()],
    };
    let (inbound, _) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(receiver.accept(), old_sender.open(&receiver_peer))
    })
    .await
    .unwrap();
    assert!(inbound.is_err());
    let (_, outbound) = tokio::time::timeout(TEST_TIMEOUT, async {
        tokio::join!(old_sender.accept(), receiver.open(&old_peer))
    })
    .await
    .unwrap();
    assert!(outbound.is_err());
}
