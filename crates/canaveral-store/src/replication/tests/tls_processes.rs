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
    time::Instant,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
};

const SEED: u64 = 94;
const PREFIX: &str = "CANAVERAL_TLS_FIXTURE ";
const LIMIT: Duration = Duration::from_secs(240);

fn issuer() -> CertifiedIssuer<'static, KeyPair> {
    let mut parameters = CertificateParams::default();
    parameters.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    CertifiedIssuer::self_signed(parameters, KeyPair::generate().unwrap()).unwrap()
}

fn certificate(
    issuer: &CertifiedIssuer<'_, KeyPair>,
    identity: PeerIdentity,
) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let mut params = CertificateParams::new(vec![identity.certificate_dns_name()]).unwrap();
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

    async fn ask(&mut self, message: Value) -> Value {
        let mut line = serde_json::to_vec(&message).unwrap();
        line.push(b'\n');
        self.input.write_all(&line).await.unwrap();
        self.input.flush().await.unwrap();
        let value = next_response(&mut self.output).await;
        assert!(
            value["error"].is_null(),
            "seed {SEED}: {message} failed: {value}"
        );
        value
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
    let mut replication = ReplicationOptions::new(tls);
    replication.timing_seed = SEED;
    replication.advertised_addresses = vec![address];
    replication.seed_peers =
        serde_json::from_str(&std::env::var("CANAVERAL_TLS_TEST_SEEDS").unwrap()).unwrap();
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
            "bootstrap" => {
                bootstrap(&store).await;
                json!({"ok":true})
            }
            "add" => {
                let peer: Peer = serde_json::from_value(request["peer"].clone()).unwrap();
                let revision = store.view().await.unwrap().effective.revision.unwrap();
                let joined = store.add_learner(peer, revision).await.unwrap();
                json!({"index":joined.index})
            }
            "promote" => {
                let voters: BTreeSet<Uuid> =
                    serde_json::from_value(request["voters"].clone()).unwrap();
                let revision = store.view().await.unwrap().effective.revision.unwrap();
                let promoted = store.transition(vec![voters], revision).await.unwrap();
                json!({"index":promoted.index})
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
    let initial = first.ask(json!({"action":"edit","sequence":1})).await;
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
        "seed {SEED}: {count} writes to three TLS processes {:?}",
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
    let (mid_append, ()) = tokio::join!(first.ask(json!({"action":"edit","sequence":2})), async {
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
    let replay = leader.ask(json!({"action":"edit","sequence":1})).await;
    assert_eq!(
        initial["outcome"], replay["outcome"],
        "seed {SEED}: TLS receipt"
    );
    let replay = leader.ask(json!({"action":"edit","sequence":2})).await;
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
    let last = leader.ask(json!({"action":"edit","sequence":3})).await;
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
    refuse_foreign_certificates(&fixture, &leader.peer).await;
    wiped.close().await;
    second.close().await;
    third.close().await;
}

async fn refuse_foreign_certificates(fixture: &Fixture, target: &Peer) {
    use rustls::{pki_types::ServerName, ClientConfig};
    use tokio::{io::AsyncReadExt, net::TcpStream};
    let rogue_ca = issuer();
    let outsider = PeerIdentity {
        node_id: Uuid::from_u128(900),
        ..target.identity
    };
    for (ca, identity) in [
        (&rogue_ca, outsider),
        (
            &fixture.issuer,
            PeerIdentity {
                installation_id: Uuid::from_u128(901),
                ..outsider
            },
        ),
    ] {
        let (leaf, key) = certificate(ca, identity);
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots(fixture.issuer.der().clone()))
                .with_client_auth_cert(vec![leaf], key)
                .unwrap();
        config.alpn_protocols = vec![WIRE_IDENTITY.1.to_vec()];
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
        .unwrap_or_else(|_| panic!("seed {SEED}: foreign peer was not closed"));
        assert!(
            result.is_err(),
            "seed {SEED}: foreign certificate received a reply"
        );
    }
}

#[tokio::test]
async fn predecessor_replication_tls_is_refused_in_both_directions() {
    use rustls::{pki_types::ServerName, server::WebPkiClientVerifier, ClientConfig, ServerConfig};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    const PREDECESSOR: &[u8] = b"canaveral-store/1";
    let ca = issuer();
    let bundle = roots(ca.der().clone());
    let identity = |node| PeerIdentity {
        installation_id: Uuid::from_u128(218),
        node_id: Uuid::from_u128(node),
        epoch: 1,
        incarnation: 1,
    };
    let (leaf, key) = certificate(&ca, identity(1));
    let current = TlsTransport::bind(
        "127.0.0.1:0".parse().unwrap(),
        bundle.clone(),
        vec![leaf],
        key,
    )
    .await
    .unwrap();

    let (leaf, key) = certificate(&ca, identity(2));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut previous_client = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(bundle.clone())
        .with_client_auth_cert(vec![leaf.clone()], key.clone_key())
        .unwrap();
    previous_client.alpn_protocols = vec![PREDECESSOR.to_vec()];
    let previous_client = TlsConnector::from(Arc::new(previous_client));

    let verify_client =
        WebPkiClientVerifier::builder_with_provider(Arc::new(bundle), provider.clone())
            .build()
            .unwrap();
    let mut previous_server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(verify_client)
        .with_single_cert(vec![leaf], key)
        .unwrap();
    previous_server.alpn_protocols = vec![PREDECESSOR.to_vec()];
    let previous_server = TlsAcceptor::from(Arc::new(previous_server));

    tokio::time::timeout(TEST_TIMEOUT, async {
        let dial = async {
            let socket = TcpStream::connect(current.local_addr().unwrap())
                .await
                .unwrap();
            let name = ServerName::try_from(current.identity().certificate_dns_name()).unwrap();
            previous_client.connect(name, socket).await
        };
        let (accepted, dialled) = tokio::join!(current.accept(), dial);
        let Err(error) = dialled else {
            panic!("predecessor client negotiated a channel");
        };
        assert!(
            matches!(
                error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<rustls::Error>()),
                Some(rustls::Error::AlertReceived(
                    rustls::AlertDescription::NoApplicationProtocol
                ))
            ),
            "unexpected TLS refusal: {error}",
        );
        assert!(accepted.is_err(), "current server accepted a predecessor");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = Peer {
            identity: identity(2),
            addresses: vec![listener.local_addr().unwrap()],
        };
        let accept = async {
            let (socket, _) = listener.accept().await.unwrap();
            previous_server.accept(socket).await
        };
        let (accepted, dialled) = tokio::join!(accept, current.open(&peer));
        assert!(dialled.is_err(), "current client dialled a predecessor");
        let Err(error) = accepted else {
            panic!("predecessor server negotiated a channel");
        };
        assert!(
            matches!(
                error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<rustls::Error>()),
                Some(rustls::Error::NoApplicationProtocol)
            ),
            "unexpected TLS refusal: {error}",
        );
    })
    .await
    .unwrap();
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

struct StalledHandshakeClock;
impl Clock for StalledHandshakeClock {
    fn now(&self) -> Instant {
        TokioClock.now()
    }
    fn sleep(&self, duration: Duration) -> Task<'_, ()> {
        if duration == DIAL_TIMEOUT {
            Box::pin(std::future::pending())
        } else {
            TokioClock.sleep(duration)
        }
    }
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
    let server = Arc::new(
        TlsTransport::bind(address, roots(ca.der().clone()), vec![leaf], key)
            .await
            .unwrap(),
    );
    let endpoint = server.local_addr().unwrap();
    let (leaf, key) = certificate(&ca, identity(2));
    let client = TlsTransport::bind(address, roots(ca.der().clone()), vec![leaf], key)
        .await
        .unwrap();
    let mut options = ReplicationOptions::new(server);
    options.clock = Arc::new(StalledHandshakeClock);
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
            Ok(Response::Progress(None))
        ),
        "seed {seed}"
    );
    store.shutdown().await.unwrap();
}
