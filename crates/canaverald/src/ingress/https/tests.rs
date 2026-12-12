use super::{hello::server_name, *};
use canaveral_domain::{HostnameCertificate, HostnameCertificateLifetime};
use std::sync::{atomic::AtomicBool, Mutex};
use tokio::io::AsyncReadExt;

const APP: &str = "app.example.com";
const API: &str = "api.example.com";
const WEB: &str = "web.example.com";
const OTHER: &str = "other.example.com";
const LIMIT: Duration = Duration::from_secs(5);

fn hello(name: &str, send_sni: bool) -> Vec<u8> {
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    config.enable_sni = send_sni;
    let mut client = rustls::ClientConnection::new(
        Arc::new(config),
        rustls::pki_types::ServerName::try_from(name.to_owned()).unwrap(),
    )
    .unwrap();
    let mut bytes = Vec::new();
    client.write_tls(&mut bytes).unwrap();
    bytes
}

fn raw_name(name: &str) -> Vec<u8> {
    assert_eq!(name.len(), APP.len());
    let mut bytes = hello(APP, true);
    let at = bytes
        .windows(APP.len())
        .position(|slice| slice == APP.as_bytes())
        .unwrap();
    bytes[at..at + APP.len()].copy_from_slice(name.as_bytes());
    bytes
}

#[test]
fn shared_https_validates_exact_sni_and_rejects_malformed_records() {
    let record = hello(APP, true);
    assert_eq!(server_name(&record).as_deref(), Some(APP));
    assert_eq!(
        server_name(&raw_name("APP.Example.COM")).as_deref(),
        Some(APP)
    );
    assert!(server_name(&hello(APP, false)).is_none());
    assert!(server_name(&raw_name("app.example.co.")).is_none());
    assert!(server_name(&raw_name("192.168.100.100")).is_none());
    assert!(server_name(b"GET / HTTP/1.1\r\n").is_none());
    for end in 0..record.len() {
        assert!(server_name(&record[..end]).is_none(), "truncation at {end}");
    }
    for (offset, replacement) in [(0, 23), (1, 4), (3, 0xff), (5, 2), (6, 1)] {
        let mut malformed = record.clone();
        malformed[offset] = replacement;
        assert!(server_name(&malformed).is_none(), "mutation at {offset}");
    }
    let fragment = 128;
    let mut fragmented = vec![22, 3, 3, 0, fragment];
    fragmented.extend_from_slice(&record[5..5 + usize::from(fragment)]);
    assert!(server_name(&fragmented).is_none());
}

#[tokio::test(start_paused = true)]
async fn shared_https_preread_bounds_time_and_bytes_and_keeps_following_data() {
    let (mut client, mut server) = tokio::io::duplex(16);
    let bytes = hello(APP, true);
    let original = bytes.clone();
    let sender = tokio::spawn(async move {
        for part in bytes.chunks(7) {
            client.write_all(part).await.unwrap();
        }
        client.write_all(b"following bytes").await.unwrap();
    });
    let (name, prefix) = read_hello(&mut server).await.unwrap();
    assert_eq!(name, APP);
    assert_eq!(prefix, original);
    let mut after = Vec::new();
    server.read_to_end(&mut after).await.unwrap();
    assert_eq!(after, b"following bytes");
    sender.await.unwrap();

    let (mut client, mut server) = tokio::io::duplex(16);
    client.write_all(&[22, 3, 3, 0x40, 0x01]).await.unwrap();
    assert_eq!(
        read_hello(&mut server).await,
        Err(HttpsRefusal::InvalidClientHello)
    );
    let (mut client, mut server) = tokio::io::duplex(16);
    client.write_all(&[22, 3]).await.unwrap();
    assert_eq!(
        read_hello(&mut server).await,
        Err(HttpsRefusal::ClientHelloTimeout)
    );
}

struct TestClock {
    boot: Uuid,
    now: AtomicU64,
}

impl Clock for TestClock {
    fn sample(&self) -> Option<(Uuid, u64)> {
        Some((self.boot, self.now.load(Ordering::Relaxed)))
    }
}

struct UnusedConnector;

impl Connector for UnusedConnector {
    fn connect<'a>(
        &'a self,
        _: &'a IngressPublication,
        _: IngressBackend,
    ) -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + 'a>> {
        panic!("HTTPS front must hand off before dialing")
    }
}

#[derive(Debug, Eq, PartialEq)]
enum WorkerEvent {
    Start(IngressRetirement, Uuid),
    Reload(IngressRetirement, Uuid),
    Handoff(IngressRetirement, Vec<u8>),
    Close(IngressRetirement),
    Stop(IngressRetirement),
}

struct Worker {
    delivered: Arc<AtomicBool>,
    events: Arc<Mutex<Vec<WorkerEvent>>>,
}

impl HostnameWorker for Worker {
    fn start(&mut self, grant: &HostnameHttpsGrant) -> io::Result<()> {
        if !self.delivered.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::NotFound.into());
        }
        self.events.lock().unwrap().push(WorkerEvent::Start(
            grant.listener,
            grant.certificate.attempt_id,
        ));
        Ok(())
    }

    fn reload(&mut self, grant: &HostnameHttpsGrant) -> io::Result<()> {
        if !self.delivered.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::NotFound.into());
        }
        self.events.lock().unwrap().push(WorkerEvent::Reload(
            grant.listener,
            grant.certificate.attempt_id,
        ));
        Ok(())
    }

    fn handoff(
        &mut self,
        grant: &HostnameHttpsGrant,
        AdmittedSocket { mut stream, prefix }: AdmittedSocket,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> {
        self.events
            .lock()
            .unwrap()
            .push(WorkerEvent::Handoff(grant.listener, prefix));
        Box::pin(async move {
            stream.write_all(b"ready").await?;
            let mut buffer = [0; 32];
            loop {
                let read = stream.read(&mut buffer).await?;
                if read == 0 {
                    return Ok(());
                }
                stream.write_all(&buffer[..read]).await?;
            }
        })
    }

    fn close_connections(&mut self, listener: IngressRetirement) {
        self.events
            .lock()
            .unwrap()
            .push(WorkerEvent::Close(listener));
    }

    fn stop(&mut self, listener: IngressRetirement) {
        self.events
            .lock()
            .unwrap()
            .push(WorkerEvent::Stop(listener));
    }
}

struct Fixture {
    engine: Engine,
    clock: Arc<TestClock>,
    projection: IngressProjection,
    delivered: Arc<AtomicBool>,
    binds: Arc<Mutex<Vec<SocketAddr>>>,
    events: Arc<Mutex<Vec<WorkerEvent>>>,
}

impl Fixture {
    fn new(delivered: bool, names: &[(&str, u128)], node_limit: u16) -> Self {
        let clock = Arc::new(TestClock {
            boot: Uuid::from_u128(1),
            now: AtomicU64::new(0),
        });
        let node = NodeActor {
            node_id: Uuid::from_u128(2),
            incarnation: 1,
        };
        let binds = Arc::new(Mutex::new(Vec::new()));
        let bound = Arc::clone(&binds);
        let events = Arc::new(Mutex::new(Vec::new()));
        let delivered = Arc::new(AtomicBool::new(delivered));
        let worker = Worker {
            delivered: Arc::clone(&delivered),
            events: Arc::clone(&events),
        };
        let engine = Engine::spawn_configured(
            node,
            clock.clone(),
            Arc::new(UnusedConnector),
            Box::new(|_| panic!("no port 80 grant")),
            Some((
                Box::new(move |_| {
                    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
                    bound.lock().unwrap().push(listener.local_addr()?);
                    Ok(listener)
                }),
                Box::new(worker),
            )),
            false,
        )
        .unwrap();
        let projection = IngressProjection {
            version: INGRESS_PROJECTION_VERSION,
            node,
            revision: 1,
            clock: 10,
            grant_deadline: 35,
            limits: canaveral_domain::IngressLimits {
                node_connections: node_limit,
                ..Default::default()
            },
            preparations: Vec::new(),
            withdrawals: Vec::new(),
            publications: Vec::new(),
            hostname_challenges: Vec::new(),
            hostname_http: Vec::new(),
            hostname_https: names
                .iter()
                .enumerate()
                .map(|(index, (name, scope))| {
                    let listener = IngressRetirement {
                        route: Object {
                            collection: Collection::Permanent {
                                project: ProjectScope {
                                    organisation_id: Uuid::from_u128(3),
                                    project_id: Uuid::from_u128(*scope),
                                },
                                resource_kind: PermanentKind::Route,
                            },
                            id: Uuid::from_u128(20 + index as u128),
                        },
                        generation: 1,
                    };
                    HostnameHttpsGrant {
                        listener,
                        hostname: (*name).into(),
                        addresses: vec!["192.0.2.1".parse().unwrap()],
                        certificate: HostnameCertificate {
                            attempt_id: Uuid::from_u128(30 + index as u128),
                            lifetime: HostnameCertificateLifetime {
                                not_before: 10,
                                expires_at: 300,
                            },
                        },
                        hostname_connections: 1,
                        project_connections: 2,
                    }
                })
                .collect(),
        };
        Self {
            engine,
            clock,
            projection,
            delivered,
            binds,
            events,
        }
    }

    fn horizon(&self) -> Horizon {
        Horizon {
            boot: self.clock.boot,
            sent_nanos: self.clock.now.load(Ordering::Relaxed),
            lease_deadline_nanos: nanos(Duration::from_secs(8)),
        }
    }

    async fn apply(&self) {
        self.engine
            .reconcile(self.horizon(), self.projection.clone(), Vec::new())
            .await
            .unwrap();
    }

    fn refresh(&mut self) {
        self.projection.revision += 1;
        self.projection.clock += 1;
        self.projection.grant_deadline += 1;
    }

    fn address(&self) -> SocketAddr {
        *self
            .binds
            .lock()
            .unwrap()
            .last()
            .expect("HTTPS listener bound")
    }

    async fn request(&self, bytes: &[u8]) -> TcpStream {
        tokio::time::timeout(LIMIT, async {
            let mut stream = TcpStream::connect(self.address()).await.unwrap();
            if let Err(error) = stream.write_all(bytes).await {
                assert!(matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                ));
            }
            stream
        })
        .await
        .unwrap()
    }

    async fn admitted(&self, name: &str) -> TcpStream {
        let mut stream = self.request(&hello(name, true)).await;
        ready(&mut stream).await;
        stream
    }
}

async fn ready(stream: &mut TcpStream) {
    let mut reply = [0; 5];
    tokio::time::timeout(LIMIT, stream.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"ready");
}

async fn closed_stream(stream: &mut TcpStream) {
    match tokio::time::timeout(LIMIT, stream.read_u8()).await.unwrap() {
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("expected silent close, received {other:?}"),
    }
}

async fn echo(stream: &mut TcpStream) {
    tokio::time::timeout(LIMIT, async {
        stream.write_all(b"x").await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), b'x');
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shared_https_binds_after_delivery_and_hands_off_exact_unmodified_hello() {
    let mut fixture = Fixture::new(false, &[(APP, 5)], 8);
    fixture.projection.hostname_https[0]
        .addresses
        .push("192.0.2.2".parse().unwrap());
    fixture.apply().await;
    assert!(fixture.binds.lock().unwrap().is_empty());
    let status = fixture.engine.https_status().await.unwrap();
    assert!(!status.hostnames[APP].listening);
    assert_eq!(
        status.hostnames[APP].refusals[&HttpsRefusal::CertificateUnavailable],
        1
    );

    fixture.delivered.store(true, Ordering::Relaxed);
    fixture.refresh();
    fixture.apply().await;
    assert_eq!(fixture.binds.lock().unwrap().len(), 2);
    assert!(fixture.engine.https_status().await.unwrap().hostnames[APP].listening);

    for bytes in [
        hello(OTHER, true),
        hello(APP, false),
        raw_name("app.example.co."),
        raw_name("192.168.100.100"),
        b"GET / HTTP/1.1\r\n".to_vec(),
    ] {
        closed_stream(&mut fixture.request(&bytes).await).await;
    }

    let original = raw_name("APP.Example.COM");
    let mut connection = TcpStream::connect(fixture.address()).await.unwrap();
    connection.write_all(&original[..3]).await.unwrap();
    connection.write_all(&original[3..]).await.unwrap();
    ready(&mut connection).await;
    let listener = fixture.projection.hostname_https[0].listener;
    assert!(fixture
        .events
        .lock()
        .unwrap()
        .contains(&WorkerEvent::Handoff(listener, original)));
}

#[tokio::test]
async fn shared_https_budgets_are_shared_by_scope_and_release_on_close() {
    let fixture = Fixture::new(true, &[(APP, 5), (API, 5), (WEB, 5), (OTHER, 6)], 3);
    fixture.apply().await;
    let app = fixture.admitted(APP).await;
    closed_stream(&mut fixture.request(&hello(APP, true)).await).await;
    let api = fixture.admitted(API).await;
    closed_stream(&mut fixture.request(&hello(WEB, true)).await).await;
    let other = fixture.admitted(OTHER).await;
    closed_stream(&mut fixture.request(&hello(WEB, true)).await).await;
    let status = fixture.engine.https_status().await.unwrap();
    assert_eq!(status.hostnames[APP].admitted, 1);
    assert_eq!(status.hostnames[API].admitted, 1);
    assert_eq!(status.hostnames[OTHER].admitted, 1);
    assert_eq!(
        status.hostnames[APP].refusals[&HttpsRefusal::HostnameConnectionLimitExhausted],
        1
    );
    assert_eq!(
        status.hostnames[WEB].refusals[&HttpsRefusal::ProjectConnectionShareExhausted],
        1
    );
    assert_eq!(
        status.unattributed[&HttpsRefusal::NodeConnectionLimitExhausted],
        1
    );
    drop(app);
    tokio::time::timeout(LIMIT, async {
        loop {
            if fixture.engine.https_status().await.unwrap().hostnames[APP].admitted == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let web = fixture.admitted(WEB).await;
    drop((api, other, web));
}

#[tokio::test]
async fn shared_https_reload_preserves_flows_and_withdrawal_and_fence_close_them() {
    let mut fixture = Fixture::new(true, &[(APP, 5), (API, 5)], 8);
    fixture.apply().await;
    let mut app = fixture.admitted(APP).await;
    let mut api = fixture.admitted(API).await;
    let listener = fixture.projection.hostname_https[0].listener;
    let renewal = Uuid::from_u128(100);
    fixture.projection.hostname_https[0].certificate.attempt_id = renewal;
    fixture.delivered.store(false, Ordering::Relaxed);
    fixture.refresh();
    fixture.apply().await;
    assert!(!fixture.engine.https_status().await.unwrap().hostnames[APP].listening);
    echo(&mut app).await;
    echo(&mut api).await;

    fixture.delivered.store(true, Ordering::Relaxed);
    fixture.refresh();
    fixture.apply().await;
    assert!(fixture
        .events
        .lock()
        .unwrap()
        .contains(&WorkerEvent::Reload(listener, renewal)));
    echo(&mut app).await;
    echo(&mut api).await;

    fixture.projection.hostname_https.remove(0);
    fixture.projection.withdrawals.push(listener);
    fixture.refresh();
    fixture
        .engine
        .restrict(
            fixture.clock.boot,
            fixture.horizon().sent_nanos,
            fixture.projection.clone(),
        )
        .await
        .unwrap();
    closed_stream(&mut app).await;
    closed_stream(&mut fixture.request(&hello(APP, true)).await).await;
    echo(&mut api).await;
    assert!(fixture
        .events
        .lock()
        .unwrap()
        .contains(&WorkerEvent::Close(listener)));
    assert!(fixture.engine.https_status().await.unwrap().hostnames[API].listening);

    fixture.engine.suspend().await.unwrap();
    closed_stream(&mut api).await;
    assert!(fixture
        .engine
        .https_status()
        .await
        .unwrap()
        .hostnames
        .is_empty());
    assert!(TcpStream::connect(fixture.address()).await.is_err());
}

#[tokio::test]
async fn shared_https_freshness_stops_accepts_before_lease_closes_live_flows() {
    let fixture = Fixture::new(true, &[(APP, 5)], 8);
    fixture.apply().await;
    let mut app = fixture.admitted(APP).await;
    fixture
        .clock
        .now
        .store(nanos(MAX_SNAPSHOT_AGE), Ordering::Relaxed);
    assert!(!fixture.engine.https_status().await.unwrap().hostnames[APP].listening);
    echo(&mut app).await;

    fixture
        .clock
        .now
        .store(fixture.horizon().lease_deadline_nanos, Ordering::Relaxed);
    closed_stream(&mut app).await;
    assert!(TcpStream::connect(fixture.address()).await.is_err());
}
