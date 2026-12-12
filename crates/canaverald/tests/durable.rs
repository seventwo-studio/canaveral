#![cfg(unix)]

use canaveral_domain::{
    Actor, Applied, Command as StoreCommand, CommandV2, CredentialKind, Mutation, Query, QueryKind,
    SetupGrant, Store, View,
};
use canaveral_store::{OpenOptions, SqliteStore};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::{
    io::Write,
    net::SocketAddr,
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_canaverald");
const PASSWORD: &str = "local durable fixture password";
const TIMEOUT: Duration = Duration::from_secs(30);

struct WorkingDirectory {
    root: tempfile::TempDir,
    config: PathBuf,
    password: PathBuf,
    session: PathBuf,
}

impl WorkingDirectory {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.json");
        std::fs::write(&config, b"{}").unwrap();
        let password = root.path().join("password");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&password)
            .unwrap()
            .write_all(PASSWORD.as_bytes())
            .unwrap();
        let session = root.path().join("session.json");
        Self {
            root,
            config,
            password,
            session,
        }
    }

    fn status_command(&self) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(["--output", "json", "status", "--local", "--config"])
            .arg(&self.config)
            .arg("--state-dir")
            .arg(self.path().join("state"))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn local_status(&self) -> Value {
        self.read_status(
            self.status_command()
                .args(["--system", "--runtime-dir"])
                .arg(self.path().join("run")),
        )
        .await
    }

    async fn read_status(&self, command: &mut Command) -> Value {
        let output = command.output().await.unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn path(&self) -> &Path {
        self.root.path()
    }
}

struct Daemon {
    process: Child,
    address: SocketAddr,
    enrolment: Option<SocketAddr>,
    stdout: Lines<BufReader<ChildStdout>>,
    logs: tokio::task::JoinHandle<()>,
}

fn replication_address() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

impl Daemon {
    fn replicated_command(work: &WorkingDirectory, port: u16) -> Command {
        let mut command = Self::command(work, port);
        command.args(["--replication-bind", &replication_address().to_string()]);
        command
    }
    fn command(work: &WorkingDirectory, port: u16) -> Command {
        let mut command = Self::base_command(work, port);
        command.arg("--runtime-dir").arg(work.path().join("run"));
        command
    }

    fn base_command(work: &WorkingDirectory, port: u16) -> Command {
        Self::base_command_with_host(work, port, "false")
    }

    fn base_command_with_host(work: &WorkingDirectory, port: u16, host: &str) -> Command {
        let mut command = Command::new(BIN);
        command
            .args([
                "--output",
                "json",
                "serve",
                "--bind",
                &format!("127.0.0.1:{port}"),
                "--config",
            ])
            .arg(&work.config)
            .arg("--state-dir")
            .arg(work.path().join("state"))
            .args(["--control", "true", "--host", host])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn start(work: &WorkingDirectory, port: u16) -> Self {
        let process = Self::command(work, port).spawn().unwrap();
        Self::from_child(process).await
    }

    async fn from_child(mut process: Child) -> Self {
        let mut messages = BufReader::new(process.stderr.take().unwrap()).lines();
        let mut enrolment = None;
        let address = timeout(TIMEOUT, async {
            while let Some(line) = messages.next_line().await.unwrap() {
                let Ok(log) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if log["fields"]["message"] == "node enrolment listening" {
                    let address: SocketAddr =
                        log["fields"]["address"].as_str().unwrap().parse().unwrap();
                    assert!(address.ip().is_loopback());
                    enrolment = Some(address);
                }
                if log["fields"]["message"] == "control role listening" {
                    let address: SocketAddr =
                        log["fields"]["address"].as_str().unwrap().parse().unwrap();
                    assert!(address.ip().is_loopback());
                    return address;
                }
            }
            panic!("daemon exited before starting its listener");
        })
        .await
        .expect("daemon startup timed out");
        let logs =
            tokio::spawn(async move { while matches!(messages.next_line().await, Ok(Some(_))) {} });
        let stdout = BufReader::new(process.stdout.take().unwrap()).lines();
        Self {
            process,
            address,
            enrolment,
            stdout,
            logs,
        }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.address)
    }

    async fn setup_path(&mut self) -> PathBuf {
        let line = timeout(TIMEOUT, self.stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        let path = PathBuf::from(value["setupCredentialFile"].as_str().unwrap());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        path
    }

    async fn login(&mut self, work: &WorkingDirectory) {
        let setup = self.setup_path().await;
        self.login_with_setup(work, &setup).await;
    }

    async fn login_with_setup(&self, work: &WorkingDirectory, setup: &Path) {
        let redeemed = self
            .cli(
                work,
                &[
                    "setup",
                    "--credential-file",
                    setup.to_str().unwrap(),
                    "--password-file",
                    work.password.to_str().unwrap(),
                    "--display-name",
                    "Local operator",
                ],
            )
            .await;
        self.cli(
            work,
            &[
                "login",
                redeemed["id"].as_str().unwrap(),
                "--password-file",
                work.password.to_str().unwrap(),
            ],
        )
        .await;
    }

    async fn cli(&self, work: &WorkingDirectory, args: &[&str]) -> Value {
        let output = timeout(TIMEOUT, async {
            loop {
                let output = Command::new(BIN)
                    .args([
                        "--output",
                        "json",
                        "--api",
                        &self.origin(),
                        "--session-file",
                    ])
                    .arg(&work.session)
                    .args(args)
                    .stdin(Stdio::null())
                    .kill_on_drop(true)
                    .output()
                    .await
                    .unwrap();
                // A concurrent apply between the two control snapshots
                // returns 503. Poll only that read, never a membership write.
                if args == ["node", "control-set"]
                    && output.status.code() == Some(7)
                    && serde_json::from_slice::<Value>(&output.stderr).is_ok_and(|problem| {
                        problem["status"] == 503 && problem["code"] == "unavailable"
                    })
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                break output;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("CLI command {} did not settle", args[0]));
        assert!(
            output.status.success(),
            "CLI command {} failed with {}\nstderr: {}",
            args[0],
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    async fn kill(&mut self) {
        self.process.start_kill().unwrap();
        let status = timeout(TIMEOUT, self.process.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    async fn stop(mut self, signal: &str) {
        let pid = self.process.id().unwrap().to_string();
        let status = Command::new("/bin/kill")
            .args([signal, &pid])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert!(timeout(TIMEOUT, self.process.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        assert!(
            self.stdout.next_line().await.unwrap().is_none(),
            "setup was published on restart"
        );
        self.logs.await.unwrap();
    }
}

#[tokio::test]
async fn acknowledged_cli_writes_survive_sigkill() {
    let work = WorkingDirectory::new();
    let mut daemon = Daemon::start(&work, 0).await;
    daemon.login(&work).await;
    let first = daemon.cli(&work, &["status"]).await;
    assert!(
        first["diagnostics"]["store"]["schemaVersion"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(first["diagnostics"]["store"]["sizeBytes"].as_u64().unwrap() > 0);
    assert!(first["diagnostics"]["store"]["lastApplied"].is_u64());
    assert_eq!(first["diagnostics"]["roles"], json!(["control"]));
    let marker_path = work.path().join("state/identity.json");
    let marker = std::fs::read(&marker_path).unwrap();
    let identity: Value = serde_json::from_slice(&marker).unwrap();
    assert_eq!(identity["installationId"], first["installation"]["id"]);
    assert_eq!(identity["nodeId"], first["diagnostics"]["nodeId"]);
    assert_eq!(
        std::fs::metadata(marker_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let local = timeout(TIMEOUT, async {
        loop {
            let status = work.local_status().await;
            if status["raftRunning"] == true {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("running daemon did not report store health");
    assert_eq!(local["storePresent"], true);
    assert_eq!(local["formatVersion"], 2);
    assert_eq!(
        local["schemaVersion"],
        canaveral_store::STATE_FORMAT_VERSION
    );
    assert_eq!(local["daemonRunning"], true);
    assert!(local["lastApplied"].is_u64());
    assert!(local["sizeBytes"].as_u64().unwrap() > 0);

    let organisation = daemon
        .cli(
            &work,
            &["org", "create", "Test organisation", "--self-owner"],
        )
        .await;
    let org = organisation["organisation"]["id"].as_str().unwrap();
    let member = organisation["firstOwnerId"].as_str().unwrap();
    let project = daemon
        .cli(
            &work,
            &["project", "--organisation", org, "create", "Test project"],
        )
        .await;
    let project_id = project["project"]["projectId"].as_str().unwrap();
    assert_eq!(project["project"]["organisationId"], org);
    let key = daemon
        .cli(
            &work,
            &[
                "key",
                "--organisation",
                org,
                "--project",
                project_id,
                "create",
                "Test key",
                "--project-read",
            ],
        )
        .await;
    let key_id = key["key"]["id"].as_str().unwrap();
    let port = daemon.address.port();
    let setup_files = std::fs::read_dir(work.path().join("run")).unwrap().count();
    daemon.kill().await;
    daemon.logs.await.unwrap();
    let local = work.local_status().await;
    assert_eq!(local["daemonRunning"], false);
    assert!(local["raftRunning"].is_null());

    let daemon = Daemon::start(&work, port).await;
    let status = daemon.cli(&work, &["status"]).await;
    assert_eq!(first["installation"], status["installation"]);
    assert_eq!(
        first["diagnostics"]["nodeId"],
        status["diagnostics"]["nodeId"]
    );
    assert!(
        status["diagnostics"]["store"]["lastApplied"]
            .as_u64()
            .unwrap()
            > first["diagnostics"]["store"]["lastApplied"]
                .as_u64()
                .unwrap()
    );
    assert_eq!(
        daemon.cli(&work, &["org", "list"]).await["items"][0]["id"],
        org
    );
    assert_eq!(
        daemon
            .cli(&work, &["member", "--organisation", org, "list"])
            .await["items"][0]["id"],
        member
    );
    assert_eq!(
        daemon
            .cli(&work, &["project", "--organisation", org, "list"])
            .await["items"][0]["project"]["projectId"],
        project_id
    );
    assert_eq!(
        daemon
            .cli(
                &work,
                &[
                    "key",
                    "--organisation",
                    org,
                    "--project",
                    project_id,
                    "list"
                ]
            )
            .await["items"][0]["id"],
        key_id
    );
    assert_eq!(
        std::fs::read_dir(work.path().join("run")).unwrap().count(),
        setup_files
    );
    daemon.stop("-TERM").await;
}

#[tokio::test]
#[ignore = "run in release mode to measure durable loopback request latency"]
async fn durable_request_latency() {
    let work = WorkingDirectory::new();
    let mut daemon = Daemon::start(&work, 0).await;
    daemon.login(&work).await;
    let session: Value = serde_json::from_slice(&std::fs::read(&work.session).unwrap()).unwrap();
    let token = session["token"].as_str().unwrap();
    let client = Client::builder()
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .unwrap();
    let path = format!("{}/api/v1/installation", daemon.origin());
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    for version in 1..=35 {
        let read = client.get(&path).bearer_auth(token);
        let write = client
            .request(Method::PATCH, &path)
            .bearer_auth(token)
            .header("Operation-Id", Uuid::new_v4().to_string())
            .header("If-Match", format!("\"{version}\""))
            .json(&json!({"name": "benchmark"}));
        for (request, timings) in [(read, &mut reads), (write, &mut writes)] {
            let at = Instant::now();
            let response = request.send().await.unwrap();
            assert!(response.status().is_success());
            assert!(!response.bytes().await.unwrap().is_empty());
            if version > 5 {
                timings.push(at.elapsed());
            }
        }
    }
    for (operation, timings) in [("read", &mut reads), ("write", &mut writes)] {
        timings.sort_unstable();
        println!(
            "{operation}: median {:?}, p95 {:?} (n={})",
            timings[14],
            timings[28],
            timings.len()
        );
    }
    // This first run printed the path before setup, which the test read.
    daemon.stop("-INT").await;
}

#[tokio::test]
async fn daemon_resumes_bootstrap_after_sigkill() {
    let work = WorkingDirectory::new();
    let mut child = Daemon::command(&work, 0)
        .env("CANAVERAL_TEST_PARK_BOOTSTRAP", "1")
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    timeout(TIMEOUT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line == "test fixture parked after durable store identity" {
                return;
            }
        }
        panic!("daemon exited before the bootstrap crash point");
    })
    .await
    .unwrap();
    assert!(!work.path().join("state/identity.json").exists());
    child.start_kill().unwrap();
    assert_eq!(child.wait().await.unwrap().signal(), Some(9));
    let mut daemon = Daemon::start(&work, 0).await;
    assert!(daemon.setup_path().await.is_file());
    assert!(work.path().join("state/identity.json").is_file());
    daemon.stop("-TERM").await;
}

#[tokio::test]
async fn store_identity_is_recovered_and_missing_database_fails_closed() {
    use canaveral_store::{OpenOptions, SqliteStore};

    let work = WorkingDirectory::new();
    let directory = work.path().join("state");
    let store_directory = directory.join("store");
    let database = store_directory.join("state.sqlite3");
    let marker = directory.join("identity.json");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&store_directory)
        .unwrap();
    let store = SqliteStore::create(&database, OpenOptions::default())
        .await
        .unwrap();
    let before = store.identity();
    store.shutdown().await.unwrap();
    assert!(!marker.exists());

    let mut daemon = Daemon::start(&work, 0).await;
    let restored: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
    assert_eq!(
        restored["installationId"],
        before.installation_id.to_string()
    );
    assert_eq!(restored["nodeId"], before.node_id.to_string());
    let _ = daemon.setup_path().await;
    daemon.stop("-TERM").await;

    std::fs::remove_file(&database).unwrap();
    let fail = |database_condition: &'static str| {
        let mut command = Daemon::command(&work, 0);
        async move {
            let output = timeout(TIMEOUT, command.output()).await.unwrap().unwrap();
            assert!(!output.status.success());
            assert!(output.stdout.is_empty(), "failed start published setup");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(database_condition),
                "start did not explain the database error"
            );
        }
    };
    fail("existing store database is missing").await;
    assert!(!database.exists(), "startup recreated a missing store");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&database)
        .unwrap();
    fail("existing store database is empty").await;
    assert_eq!(std::fs::metadata(&database).unwrap().len(), 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&marker).unwrap()).unwrap(),
        restored
    );
    std::fs::remove_dir_all(&store_directory).unwrap();
    fail("existing store database is missing").await;
    assert!(
        !store_directory.exists(),
        "startup recreated a missing store directory"
    );
}

#[tokio::test]
async fn system_install_contract() {
    let work = WorkingDirectory::new();
    let process = Daemon::command(&work, 0)
        .args(["--system", "--installation-name", "Installer fixture"])
        .spawn()
        .unwrap();
    let daemon = Daemon::from_child(process).await;
    let setup = work.path().join("state/operator-setup.token");
    let metadata = std::fs::metadata(&setup).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let status_file = work.path().join("run/status.json");
    let status = timeout(TIMEOUT, async {
        loop {
            let status = work.local_status().await;
            if status["installationName"] == "Installer fixture" {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("system daemon did not publish local installation diagnostics");
    let fields = status
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        fields,
        [
            "daemonRunning",
            "formatVersion",
            "installationName",
            "lastApplied",
            "mesh",
            "observedAt",
            "raftRunning",
            "schemaVersion",
            "sizeBytes",
            "snapshotBuildFailures",
            "snapshotLastIndex",
            "storePresent",
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(status["daemonRunning"], true);
    assert_eq!(status["mesh"]["condition"], "mesh_unavailable");
    assert_eq!(status["raftRunning"], true);
    assert_eq!(status["snapshotBuildFailures"], 0);
    assert!(status["snapshotLastIndex"].is_null());
    assert_eq!(
        std::fs::metadata(status_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let response = Client::builder()
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .unwrap()
        .get(format!("{}/api/v1/installation", daemon.origin()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

    daemon
        .cli(
            &work,
            &[
                "setup",
                "--credential-file",
                setup.to_str().unwrap(),
                "--password-file",
                work.password.to_str().unwrap(),
                "--display-name",
                "Local operator",
            ],
        )
        .await;
    timeout(TIMEOUT, async {
        while setup.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("redeemed system setup file was not removed");
    daemon.stop("-TERM").await;
    let offline = work.local_status().await;
    assert_eq!(offline["daemonRunning"], false);
    assert!(offline["raftRunning"].is_null());
    assert!(offline.get("installationName").is_none());
    let process = Daemon::command(&work, 0).arg("--system").spawn().unwrap();
    let daemon = Daemon::from_child(process).await;
    timeout(TIMEOUT, async {
        loop {
            let status = work.local_status().await;
            if status["raftRunning"] == true {
                assert_eq!(status["installationName"], "Installer fixture");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("system daemon did not reopen its store");
    assert!(!setup.exists());
    daemon.stop("-TERM").await;
}

#[tokio::test]
async fn nested_runtime_first_boot_and_restart() {
    let work = WorkingDirectory::new();
    let state = work.path().join("state");
    let runtime = state.join("runtime");
    let store = state.join("store");
    // macOS keeps its normal sibling runtime default. Use configuration to
    // exercise the same nested layout when running this test there.
    if cfg!(target_os = "macos") {
        std::fs::write(
            &work.config,
            serde_json::to_vec(&json!({"runtime_dir": runtime})).unwrap(),
        )
        .unwrap();
    }
    let start = || {
        Daemon::base_command(&work, 0)
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("CANAVERAL_CORE_RUNTIME_DIR")
            .spawn()
            .unwrap()
    };
    let mut daemon = Daemon::from_child(start()).await;
    let setup = daemon.setup_path().await;
    assert_eq!(setup, state.join("operator-setup.token"));
    let token = std::fs::read_to_string(&setup).unwrap();
    assert!(runtime.join("status.lock").is_file());
    assert!(store.join("state.sqlite3").is_file());
    assert_eq!(
        std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(state.join("identity.json").is_file());
    assert!(!store.join("status.lock").exists());
    let marker = std::fs::read(state.join("identity.json")).unwrap();
    daemon.stop("-TERM").await;

    let daemon = Daemon::from_child(start()).await;
    timeout(TIMEOUT, async {
        loop {
            let status = work
                .read_status(
                    work.status_command()
                        .env_remove("XDG_RUNTIME_DIR")
                        .env_remove("CANAVERAL_CORE_RUNTIME_DIR"),
                )
                .await;
            if status["raftRunning"] == true {
                assert_eq!(status["storePresent"], true);
                assert!(status["sizeBytes"].as_u64().unwrap() > 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("restarted daemon did not report nested store health");
    let recovered = daemon
        .cli(
            &work,
            &["setup-credential", "--state-dir", state.to_str().unwrap()],
        )
        .await;
    assert!(
        recovered["setupCredential"].as_str() == Some(&token),
        "setup credential changed"
    );
    assert_eq!(std::fs::read(state.join("identity.json")).unwrap(), marker);
    daemon.stop("-TERM").await;
}

#[tokio::test]
async fn serve_explicitly_enables_ordinary_renewal_on_the_committed_sole_voter() {
    let work = WorkingDirectory::new();
    let process = Daemon::replicated_command(&work, 0)
        .args([
            "--enrolment-bind",
            "127.0.0.1:0",
            "--ordinary-renewal",
            "true",
        ])
        .spawn()
        .unwrap();
    let mut daemon = Daemon::from_child(process).await;
    assert!(daemon.enrolment.is_some());
    daemon.login(&work).await;
    let host = WorkingDirectory::new();
    let node = join_replication_fixture(&daemon, &work, &host).await;
    let enrolment: Value = serde_json::from_slice(
        &std::fs::read(host.path().join("state/node-enrolment.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        enrolment["checkpoint"]["voterSets"][0]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let organisation = Uuid::new_v4().to_string();
    daemon
        .cli(
            &work,
            &[
                "org",
                "create",
                "executor",
                "--self-owner",
                "--id",
                &organisation,
            ],
        )
        .await;
    let tenancy = json!({"kind":"dedicated","organisationId":organisation});
    let file = work.path().join("tenancy.json");
    std::fs::write(&file, tenancy.to_string()).unwrap();
    let version = daemon.cli(&work, &["node", "show", &node]).await["version"]
        .as_u64()
        .unwrap()
        .to_string();
    let updated = daemon
        .cli(
            &work,
            &[
                "node",
                "update",
                &node,
                "--version",
                &version,
                "--tenancy-file",
                file.to_str().unwrap(),
            ],
        )
        .await;
    assert_eq!(updated["cluster"]["tenancy"], tenancy);
    daemon.stop("-TERM").await;

    let process = Daemon::command(&work, 0)
        .env("CANAVERAL_CORE_ORDINARY_RENEWAL", "true")
        .spawn()
        .unwrap();
    let restarted = Daemon::from_child(process).await;
    assert!(restarted.enrolment.is_some());
    restarted.stop("-TERM").await;
}

#[tokio::test]
async fn first_voter_enrols_as_host_and_reopens_with_ordinary_renewal() {
    let work = WorkingDirectory::new();
    let state = work.path().join("state");
    let enrolment = state.join("node-enrolment.json");
    let bind = replication_address().to_string();
    let start = |port| {
        let mut command = Daemon::base_command_with_host(&work, port, "true");
        command.args(["--replication-bind", &bind]);
        command
            .arg("--runtime-dir")
            .arg(work.path().join("run"))
            .env("CANAVERAL_HOST_EXECUTOR_QUEUE", work.path().join("queue"))
            .args([
                "--ordinary-renewal",
                "true",
                "--enrolment-bind",
                "127.0.0.1:0",
            ]);
        command
    };
    let mut daemon = Daemon::from_child(start(0).spawn().unwrap()).await;
    // Both restarts reopen the same API origin used by the operator session.
    let api_port = daemon.address.port();
    let first = timeout(TIMEOUT, async {
        loop {
            match std::fs::read(&enrolment) {
                Ok(bytes) => break serde_json::from_slice::<Value>(&bytes).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("could not read bootstrap member identity: {error}"),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("first voter did not persist its member identity");
    let marker: Value =
        serde_json::from_slice(&std::fs::read(state.join("identity.json")).unwrap()).unwrap();
    assert_eq!(first["node_id"], marker["nodeId"]);
    assert_eq!(first["installation_id"], marker["installationId"]);
    assert_eq!(first["phase"]["certificate"]["subject"]["incarnation"], 1);
    assert_eq!(
        first["checkpoint"]["voterSets"],
        json!([[marker["nodeId"]]])
    );
    assert_eq!(
        std::fs::metadata(&enrolment).unwrap().permissions().mode() & 0o777,
        0o600
    );
    daemon.login(&work).await;

    let joined = WorkingDirectory::new();
    join_replication_fixture(&daemon, &work, &joined).await;
    let rejected = timeout(
        TIMEOUT,
        Daemon::command(&joined, 0)
            .args([
                "--ordinary-renewal",
                "true",
                "--replication-bind",
                "127.0.0.1:0",
            ])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr)
        .contains("ordinary_renewal_requires_single_voter"));
    daemon.kill().await;

    let restarted = Daemon::from_child(
        start(api_port)
            .args(["--node-renew-before-seconds", "86400"])
            .spawn()
            .unwrap(),
    )
    .await;
    assert_eq!(restarted.enrolment, daemon.enrolment);
    let renewed = timeout(TIMEOUT, async {
        loop {
            let state: Value = serde_json::from_slice(&std::fs::read(&enrolment).unwrap()).unwrap();
            if state["phase"]["certificate"]["certificate"]
                != first["phase"]["certificate"]["certificate"]
            {
                break state;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("restarted control daemon did not renew its member certificate");
    assert_eq!(
        renewed["phase"]["certificate"]["subject"],
        first["phase"]["certificate"]["subject"]
    );
    assert_eq!(renewed["checkpoint"], first["checkpoint"]);
    assert!(renewed["private_key"].is_string() && renewed["private_key"] == first["private_key"]);
    restarted.stop("-TERM").await;

    std::fs::write(&enrolment, b"{").unwrap();
    let control_only = Daemon::from_child(start(api_port).spawn().unwrap()).await;
    let node = marker["nodeId"].as_str().unwrap();
    let shown = control_only.cli(&work, &["node", "show", node]).await;
    assert_eq!(shown["id"], node);
    assert_eq!(shown["cluster"]["roles"]["control"], true);
    assert_eq!(std::fs::read(&enrolment).unwrap(), b"{");
    control_only.stop("-TERM").await;
}

#[tokio::test]
async fn serve_refuses_ordinary_renewal_without_the_control_store_and_listener() {
    let bind = replication_address().to_string();
    for (name, args) in [
        ("ordinary_renewal_requires_control", &[][..]),
        ("ordinary_renewal_requires_replicated_store", &[][..]),
        (
            "ordinary_renewal_requires_enrolment_listener",
            &["--replication-bind", bind.as_str()][..],
        ),
    ] {
        let work = WorkingDirectory::new();
        let mut command = Daemon::command(&work, 0);
        if name == "ordinary_renewal_requires_control" {
            std::fs::write(
                &work.config,
                br#"{"ordinary_renewal":true,"control":false}"#,
            )
            .unwrap();
            // Base command explicitly enables control. Start a host-role
            // command without that override so the file can select the role.
            command = Command::new(BIN);
            command.args(["serve", "--config"]).arg(&work.config);
        } else {
            if name == "ordinary_renewal_requires_replicated_store" {
                let state = work.path().join("state");
                std::fs::create_dir(&state).unwrap();
                std::fs::set_permissions(&state, PermissionsExt::from_mode(0o700)).unwrap();
                std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(state.join("identity.json"))
                    .unwrap()
                    .write_all(br#"{"replicated":false}"#)
                    .unwrap();
            }
            command
                .env("CANAVERAL_CORE_ORDINARY_RENEWAL", "true")
                .args(args);
        }
        let output = timeout(TIMEOUT, command.kill_on_drop(true).output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(name),
            "{output:?}"
        );
    }
}

#[tokio::test]
async fn flat_store_is_refused_without_provisioning() {
    let work = WorkingDirectory::new();
    let state = work.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let database = state.join("state.sqlite3");
    for flat_file in [&database, &state.join("state.sqlite3-wal")] {
        std::fs::write(flat_file, b"old development store").unwrap();
        let output = Daemon::command(&work, 0).output().await.unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("old flat-layout store"));
        assert!(error.contains("--state-dir"));
        assert_eq!(std::fs::read(flat_file).unwrap(), b"old development store");
        for path in ["store", "identity.json", "operator-setup.token"] {
            assert!(!state.join(path).exists());
        }
        std::fs::remove_file(flat_file).unwrap();
    }
}

#[tokio::test]
async fn pending_foreground_setup_survives_loss_of_runtime_files() {
    let work = WorkingDirectory::new();
    let mut daemon = Daemon::start(&work, 0).await;
    let path = daemon.setup_path().await;
    assert_eq!(path, work.path().join("state/operator-setup.token"));
    let original = std::fs::read_to_string(&path).unwrap();
    daemon.stop("-TERM").await;
    std::fs::remove_dir_all(work.path().join("run")).unwrap();
    let daemon = Daemon::start(&work, 0).await;
    let state = work.path().join("state");
    let state = state.to_str().unwrap();
    let args = ["setup-credential", "--state-dir", state];
    let recovered = daemon.cli(&work, &args).await;
    assert!(
        recovered["setupCredential"].as_str() == Some(&original),
        "installed setup credential changed"
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let weak_mode = Command::new(BIN).args(args).output().await.unwrap();
    assert!(!weak_mode.status.success() && weak_mode.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&weak_mode.stderr).contains(&original));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let body = json!({"token": original, "displayName": "Operator", "password": PASSWORD});
    let client = Client::builder()
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .unwrap();
    let request = || {
        client
            .put(format!("{}/api/v1/auth/setup", daemon.origin()))
            .header("Operation-Id", Uuid::new_v4().to_string())
            .json(&body)
    };
    assert_eq!(request().send().await.unwrap().status(), 201);
    assert_eq!(request().send().await.unwrap().status(), 401);
    timeout(TIMEOUT, async {
        while path.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("redeemed foreground setup file was not removed");
    daemon.stop("-TERM").await;
}

#[test]
fn state_format_version_is_a_standalone_probe() {
    let work = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(BIN)
        .arg("--state-format-version")
        .env_clear()
        .env("CANAVERAL_CORE_API", "invalid URL: should never be parsed")
        .current_dir(work.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let (schema, raft) = (
        canaveral_store::STATE_FORMAT_VERSION,
        canaveral_store::RAFT_FORMAT_VERSION,
    );
    assert_eq!((schema, raft), (48, 45));
    let snapshot = canaveral_store::SNAPSHOT_FORMAT;
    assert_eq!(snapshot, "CNVSNP40");
    assert_eq!(
        output.stdout,
        format!("schema={schema} raft={raft} snapshot={snapshot}\n").as_bytes()
    );
    assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
}

#[test]
fn verbose_version_reports_dashboard_embedding() {
    for args in [["--version", "--verbose"], ["--verbose", "--version"]] {
        let output = std::process::Command::new(BIN)
            .args(args)
            .env_clear()
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        let dashboard = if let Some(digest) = canaverald::embedded_digest() {
            assert_eq!(digest.len(), 64);
            assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
            format!("yes (sha256:{digest})")
        } else {
            "no".to_owned()
        };
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "canaverald {}\nembedded dashboard: {dashboard}\n",
                env!("CARGO_PKG_VERSION")
            ),
        );
    }
}

#[tokio::test]
async fn provisioned_replica_refuses_to_bootstrap_after_database_loss() {
    let work = WorkingDirectory::new();
    let state = work.path().join("state");
    let provision_file = state.join("replica-bootstrap.json");
    for bind in ["0.0.0.0:47123", "[::]:47123", "127.0.0.1:0"] {
        assert_startup_refused(
            Daemon::command(&work, 0).args(["--replication-bind", bind]),
            "replication bind requires a specific IP address and a nonzero port",
        )
        .await;
        assert!(!provision_file.exists());
        assert!(!state.join("control-ca.json").exists());
        assert!(!state.join("store/state.sqlite3").exists());
    }
    let bind = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let process = Daemon::command(&work, 0)
        .args(["--replication-bind", &bind.to_string()])
        .spawn()
        .unwrap();
    let mut daemon = Daemon::from_child(process).await;
    let marker = state.join("identity.json");
    let original = std::fs::read(&marker).unwrap();
    let provision: Value =
        serde_json::from_slice(&std::fs::read(&provision_file).unwrap()).unwrap();
    assert_eq!(provision["ready"], true);
    assert_eq!(provision["bind"], bind.to_string());
    assert_eq!(
        serde_json::from_slice::<Value>(&original).unwrap()["replicated"],
        true
    );
    assert!(daemon.setup_path().await.is_file());
    daemon.stop("-TERM").await;

    assert_startup_refused(
        Daemon::command(&work, 0).args(["--replication-bind", "127.0.0.1:0"]),
        "replication bind is fixed at creation",
    )
    .await;
    Daemon::start(&work, 0).await.stop("-TERM").await;

    let held = work.path().join("held-provision");
    std::fs::rename(&provision_file, &held).unwrap();
    let missing_provision = timeout(TIMEOUT, Daemon::command(&work, 0).output())
        .await
        .unwrap()
        .unwrap();
    assert!(!missing_provision.status.success());
    assert!(String::from_utf8_lossy(&missing_provision.stderr)
        .contains("replicated store provisioning is missing"));
    let ca = state.join("control-ca.json");
    let held_ca = work.path().join("held-ca");
    std::fs::rename(&ca, &held_ca).unwrap();
    std::fs::remove_file(&marker).unwrap();
    let missing_all_provisioning = timeout(TIMEOUT, Daemon::command(&work, 0).output())
        .await
        .unwrap()
        .unwrap();
    assert!(!missing_all_provisioning.status.success());
    assert!(String::from_utf8_lossy(&missing_all_provisioning.stderr)
        .contains("store replication mode does not match local provisioning"));
    assert!(!marker.exists());
    std::fs::rename(&held_ca, &ca).unwrap();
    std::fs::rename(&held, &provision_file).unwrap();
    std::fs::write(&marker, &original).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();

    let database = state.join("store/state.sqlite3");
    std::fs::remove_file(&database).unwrap();
    let result = timeout(TIMEOUT, Daemon::command(&work, 0).output())
        .await
        .unwrap()
        .unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("missing"));
    assert!(!database.exists());
    assert_eq!(std::fs::read(marker).unwrap(), original);
}

async fn assert_startup_refused(command: &mut Command, diagnostic: &str) {
    let result = timeout(TIMEOUT, command.output()).await.unwrap().unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    assert!(stderr.contains(diagnostic), "{stderr}");
}

#[tokio::test]
async fn fresh_daemon_is_standalone_and_expires_setup_credentials() {
    let work = WorkingDirectory::new();
    let mut daemon = Daemon::start(&work, 0).await;
    let setup_path = daemon.setup_path().await;
    let state = work.path().join("state");
    assert!(!state.join("replica-bootstrap.json").exists());
    daemon.stop("-TERM").await;

    assert_startup_refused(
        Daemon::command(&work, 0).args(["--replication-bind", "127.0.0.1:47123"]),
        "a standalone store cannot set a replication address",
    )
    .await;
    assert!(!state.join("replica-bootstrap.json").exists());

    // Install a short-lived setup grant so the running daemon can expire it.
    let store = SqliteStore::open(&state.join("store/state.sqlite3"), OpenOptions::default())
        .await
        .unwrap();
    assert!(store.ephemeral_clock_available().await.unwrap());
    let clock = || Query {
        actor: Actor::Internal,
        at: 0,
        kind: QueryKind::Clock,
    };
    let View::Clock(at) = store.read(clock()).await.unwrap().unwrap().value else {
        panic!("clock view expected");
    };
    let kind = CredentialKind::Setup;
    let token = format!(
        "{}AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
        kind.prefix()
    );
    let verifier = kind.verifier(&token).unwrap();
    let expires_at = at + 2;
    let result = store
        .propose(StoreCommand::V2(CommandV2 {
            actor: Actor::Internal,
            at,
            if_match: None,
            operation: None,
            mutation: Mutation::RefreshOperatorSetup {
                setup: SetupGrant {
                    id: Uuid::new_v4(),
                    verifier,
                    expires_at,
                },
            },
        }))
        .await
        .unwrap();
    assert_eq!(result, Applied::Empty.into());
    store.shutdown().await.unwrap();
    std::fs::write(&setup_path, token).unwrap();

    let daemon = Daemon::start(&work, 0).await;
    timeout(TIMEOUT, async {
        while setup_path.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("expired setup credential file was not removed");
    daemon.stop("-TERM").await;

    let store = SqliteStore::open(&state.join("store/state.sqlite3"), OpenOptions::default())
        .await
        .unwrap();
    let View::Clock(at) = store.read(clock()).await.unwrap().unwrap().value else {
        panic!("clock view expected");
    };
    assert!(at >= expires_at);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn unenrolled_host_only_startup_requires_enrolment() {
    let work = WorkingDirectory::new();
    assert_startup_refused(
        Command::new(BIN)
            .args(["serve", "--control", "false", "--host", "true", "--config"])
            .arg(&work.config)
            .arg("--state-dir")
            .arg(work.path().join("state"))
            .kill_on_drop(true),
        "a host-only daemon must enrol before starting",
    )
    .await;
    assert!(!work.path().join("state/store").exists());
}

#[tokio::test]
async fn join_material_requires_an_advertised_endpoint() {
    let work = WorkingDirectory::new();
    let mut daemon = Daemon::start(&work, 0).await;
    daemon.login(&work).await;
    let session: Value = serde_json::from_slice(&std::fs::read(&work.session).unwrap()).unwrap();
    let response = reqwest::Client::new()
        .get(format!(
            "{}/api/v1/installation/join-material",
            daemon.origin()
        ))
        .bearer_auth(session["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["code"], "enrolment_unavailable");
    daemon.stop("-TERM").await;

    let work = WorkingDirectory::new();
    let mut daemon = Daemon::from_child(
        Daemon::command(&work, 0)
            .args(["--enrolment-bind", "127.0.0.1:0"])
            .spawn()
            .unwrap(),
    )
    .await;
    daemon.login(&work).await;
    let session: Value = serde_json::from_slice(&std::fs::read(&work.session).unwrap()).unwrap();
    let client = reqwest::Client::new();
    let material = timeout(TIMEOUT, async {
        loop {
            let response = client
                .get(format!(
                    "{}/api/v1/installation/join-material",
                    daemon.origin()
                ))
                .bearer_auth(session["token"].as_str().unwrap())
                .send()
                .await
                .unwrap();
            if response.status().is_success() {
                break response.json::<Value>().await.unwrap();
            }
            assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(material["endpoints"], json!([daemon.enrolment.unwrap()]));
    assert!(!material["authorities"].as_array().unwrap().is_empty());
    let offer = daemon.cli(&work, &["join-token", "create"]).await;
    assert!(offer["joinString"].as_str().unwrap().starts_with("cnv1."));
    let marker: Value =
        serde_json::from_slice(&std::fs::read(work.path().join("state/identity.json")).unwrap())
            .unwrap();
    assert_ne!(marker["replicated"], true);
    daemon.stop("-TERM").await;
}

#[tokio::test]
async fn addressless_leader_can_commit_its_api_address() {
    use canaveral_store::replication::{
        ControlEndpoints, MembershipChange, MembershipIntent, PeerIdentity,
    };

    let work = WorkingDirectory::new();
    let mut daemon =
        Daemon::from_child(Daemon::replicated_command(&work, 0).spawn().unwrap()).await;
    let setup = daemon.setup_path().await;
    daemon.stop("-TERM").await;
    let store = open_fixture_replica(&work).await;
    let identity = PeerIdentity::from_marker(store.marker(), 1);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let operation_id = Uuid::new_v4();
    store
        .prepare_membership(MembershipIntent {
            operation_id,
            expected_revision: revision,
            change: MembershipChange::UpdateEndpoints {
                identity,
                endpoints: ControlEndpoints::default(),
                leaf_spki: None,
            },
        })
        .await
        .unwrap();
    store
        .apply_membership(operation_id, revision)
        .await
        .unwrap();
    assert_eq!(store.leader_barrier().await.unwrap().api_address, None);
    store.shutdown().await.unwrap();

    // The old API port can be taken while the offline store is open.
    // Authenticate on the restarted listener because sessions bind to an origin.
    let daemon = Daemon::start(&work, 0).await;
    let address = daemon.address;
    daemon.login_with_setup(&work, &setup).await;
    let status = daemon.cli(&work, &["node", "control-set"]).await;
    let current = &status["current"];
    let expected =
        json!({"term":current["term"],"index":current["index"],"leader":current["leader"]});
    let request = work.path().join("restore-address.json");
    let operation = Uuid::new_v4().to_string();
    let args = [
        "node",
        "membership",
        request.to_str().unwrap(),
        "--operation-id",
        &operation,
    ];
    std::fs::write(&request, json!({"action":"prepare","expectedRevision":expected,"change":
        {"UpdateEndpoints":{"identity":identity,"endpoints":{"replication":[],"enrolment":[],"api":address},"leaf_spki":null}}}).to_string()).unwrap();
    daemon.cli(&work, &args).await;
    std::fs::write(
        &request,
        json!({"action":"apply","expectedRevision":expected}).to_string(),
    )
    .unwrap();
    daemon.cli(&work, &args).await;
    daemon.stop("-TERM").await;
    let store = open_fixture_replica(&work).await;
    assert_eq!(
        store.leader_barrier().await.unwrap().api_address,
        Some(address)
    );
    store.shutdown().await.unwrap();
}

async fn join_replication_fixture(
    leader: &Daemon,
    control: &WorkingDirectory,
    host: &WorkingDirectory,
) -> String {
    let offer = leader.cli(control, &["join-token", "create"]).await;
    let file = host.path().join("offer");
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&file)
        .unwrap()
        .write_all(offer["joinString"].as_str().unwrap().as_bytes())
        .unwrap();
    let joined = Command::new(BIN)
        .args(["--output", "json", "join", "--state-dir"])
        .arg(host.path().join("state"))
        .arg("--offer-file")
        .arg(&file)
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        joined.status.success(),
        "join failed: {}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let joined: Value = serde_json::from_slice(&joined.stdout).unwrap();
    joined["nodeId"].as_str().unwrap().to_owned()
}

async fn learner_request(host: &WorkingDirectory, address: SocketAddr) -> Value {
    let request = Command::new(BIN)
        .args(["--output", "json", "control-request", "--state-dir"])
        .arg(host.path().join("state"))
        .args(["--replication-address", &address.to_string()])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        request.status.success(),
        "control request failed: {}",
        String::from_utf8_lossy(&request.stderr)
    );
    serde_json::from_slice(&request.stdout).unwrap()
}

async fn start_reporting_host(host: &WorkingDirectory) -> Child {
    let mut child = Daemon::command(host, 0).spawn().unwrap();
    let mut logs = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut observed = Vec::new();
    timeout(TIMEOUT, async {
        while let Some(line) = logs.next_line().await.unwrap() {
            observed.push(line.clone());
            if observed.len() > 32 {
                observed.remove(0);
            }
            let Ok(log) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if log["fields"]["message"] == "node inventory contact established" {
                return;
            }
        }
        panic!("the returning host exited before reporting inventory");
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "the returning host did not report inventory: {error}; logs: {}",
            observed.join("\n")
        )
    });
    child
}

#[tokio::test]
async fn store_rolls_back_control_authority_removal() {
    use canaveral_domain::{
        Actor, Applied, Command, CommandV2, CredentialKind, ErrorCode, Fingerprint, Mutation,
        NodeActor, NodeRoles, Operation, Outcome, Store,
    };
    use canaveral_store::replication::{
        MembershipChange, MembershipDomainEffect, MembershipIntent,
    };

    let control = WorkingDirectory::new();
    let host = WorkingDirectory::new();
    let mut daemon = Daemon::from_child(
        Daemon::replicated_command(&control, 0)
            .args(["--enrolment-bind", "127.0.0.1:0"])
            .spawn()
            .unwrap(),
    )
    .await;
    daemon.login(&control).await;
    let candidate = join_replication_fixture(&daemon, &control, &host).await;
    let shown = daemon.cli(&control, &["node", "show", &candidate]).await;
    let version = shown["version"].as_u64().unwrap().to_string();
    let roles = control.path().join("roles.json");
    std::fs::write(&roles, br#"{"control":true,"host":[]}"#).unwrap();
    daemon
        .cli(
            &control,
            &[
                "node",
                "update",
                &candidate,
                "--version",
                &version,
                "--roles-file",
                roles.to_str().unwrap(),
            ],
        )
        .await;
    let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let change = learner_request(&host, reserved.local_addr().unwrap()).await;
    daemon.stop("-TERM").await;

    let session: Value = serde_json::from_slice(&std::fs::read(&control.session).unwrap()).unwrap();
    let actor = Actor::Session(
        CredentialKind::Session
            .verifier(session["token"].as_str().unwrap())
            .unwrap(),
    );
    let store = open_fixture_replica(&control).await;
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let operation = Uuid::new_v4();
    let change: MembershipChange = serde_json::from_value(change).unwrap();
    let MembershipChange::AddLearner {
        peer,
        ca,
        leaf_spki,
        ..
    } = &change
    else {
        panic!("expected a learner request");
    };
    let snapshot = store.read_control_snapshot().await.unwrap().unwrap();
    let current_ca = snapshot
        .nodes
        .iter()
        .find(|row| row.id == store.identity().node_id)
        .and_then(|row| row.cluster.control_ca.clone())
        .unwrap();
    let mut enrolled = snapshot
        .nodes
        .into_iter()
        .find(|row| row.id == peer.identity.node_id)
        .unwrap();
    let effect = canaverald::ControlDomainEffect;
    let eligible = |node: &canaveral_domain::Node| {
        effect.eligible_learner(Some(node), peer, ca, leaf_spki.as_deref())
    };
    assert!(eligible(&enrolled));
    let mut stale = enrolled.clone();
    stale.cluster.state = canaveral_domain::NodeState::Removed;
    assert!(!eligible(&stale));
    stale = enrolled.clone();
    stale.cluster.incarnation += 1;
    assert!(!eligible(&stale));
    enrolled.cluster.control_ca = Some(current_ca);
    assert!(!canaverald::ControlDomainEffect.eligible_learner(
        Some(&enrolled),
        peer,
        ca,
        leaf_spki.as_deref()
    ));
    store
        .prepare_membership(MembershipIntent {
            operation_id: operation,
            expected_revision: revision,
            change,
        })
        .await
        .unwrap();
    store.apply_membership(operation, revision).await.unwrap();
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for node_id in [store.identity().node_id, candidate.parse().unwrap()] {
        let node = NodeActor {
            node_id,
            incarnation: 1,
        };
        for (attempt, mutation) in [
            Mutation::ConfigureNode {
                node,
                name: None,
                roles: Some(NodeRoles::default()),
                budgets: None,
                tenancy: None,
            },
            Mutation::RemoveNode { node, force: false },
        ]
        .into_iter()
        .enumerate()
        {
            let before = store.read_control_snapshot().await.unwrap().unwrap();
            let version = before
                .nodes
                .iter()
                .find(|row| row.id == node_id)
                .unwrap()
                .version;
            let id = Uuid::new_v4();
            let command = Command::V2(CommandV2 {
                actor,
                at,
                operation: Some(Operation {
                    id,
                    fingerprint: Fingerprint::of(b"withdraw control"),
                }),
                if_match: Some(version),
                mutation,
            });
            assert!(matches!(
                store.propose(command).await.unwrap(),
                Outcome::V1(Applied::Rejected(ErrorCode::ControlMembershipRequired))
            ));
            let after = store.read_control_snapshot().await.unwrap().unwrap();
            assert_eq!(before.nodes, after.nodes);
            assert_eq!(before.cursor, after.cursor);
            let renamed = store
                .propose(Command::V2(CommandV2 {
                    actor,
                    at,
                    operation: Some(Operation {
                        id,
                        fingerprint: Fingerprint::of(b"keep control"),
                    }),
                    if_match: Some(version),
                    mutation: Mutation::ConfigureNode {
                        node,
                        name: Some(format!("Control fixture {attempt}")),
                        roles: None,
                        budgets: None,
                        tenancy: None,
                    },
                }))
                .await
                .unwrap();
            assert!(matches!(renamed, Outcome::V1(Applied::Resource(_))));
        }
    }
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn three_daemons_grow_and_fence_lost_quorum() {
    let started = Instant::now();
    let seed: u64 = std::env::var("CANAVERAL_TEST_SEED")
        .map_or(Ok(1729), |value| value.parse())
        .unwrap();
    eprintln!("three-daemon scenario seed {seed}");
    let control = WorkingDirectory::new();
    let hosts = [WorkingDirectory::new(), WorkingDirectory::new()];
    let start = |work: &WorkingDirectory, api: u16, raft: u16, join: u16| {
        let raft = if raft == 0 {
            replication_address().port()
        } else {
            raft
        };
        Daemon::command(work, api)
            .args([
                "--replication-bind",
                &format!("127.0.0.1:{raft}"),
                "--enrolment-bind",
                &format!("127.0.0.1:{join}"),
            ])
            .spawn()
            .unwrap()
    };
    let mut leader = Daemon::from_child(start(&control, 0, 0, 0)).await;
    let provision: Value = serde_json::from_slice(
        &std::fs::read(control.path().join("state/replica-bootstrap.json")).unwrap(),
    )
    .unwrap();
    let bound: SocketAddr = provision["bind"].as_str().unwrap().parse().unwrap();
    assert!(bound.ip().is_loopback());
    let raft = bound.port();
    leader.login(&control).await;
    let offline_host = WorkingDirectory::new();
    let offline_id = join_replication_fixture(&leader, &control, &offline_host).await;
    let session: Value = serde_json::from_slice(&std::fs::read(&control.session).unwrap()).unwrap();
    let token = session["token"].as_str().unwrap();
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    let submit = |addr: SocketAddr, op: Uuid, body: Value| {
        client
            .put(format!(
                "http://{addr}/api/v1/installation/control-membership"
            ))
            .bearer_auth(token)
            .header("Operation-Id", op.to_string())
            .json(&body)
            .send()
    };
    let revision = |status: Value| {
        let current = &status["current"];
        json!({"term":current["term"],"index":current["index"],"leader":current["leader"]})
    };
    let control_set = |addr| {
        let client = &client;
        async move {
            timeout(TIMEOUT, async {
                loop {
                    let response = client
                        .get(format!("http://{addr}/api/v1/installation/control-set"))
                        .bearer_auth(token)
                        .send()
                        .await
                        .unwrap();
                    if response.status() == 200 {
                        return response.json::<Value>().await.unwrap();
                    }
                    assert_eq!(response.status(), 503, "{}", response.text().await.unwrap());
                    tokio::time::sleep(Duration::from_millis(70 + seed % 61)).await;
                }
            })
            .await
            .expect("control set did not reach a verified quorum")
        }
    };
    let status = control_set(leader.address).await;
    let leader_id = status["current"]["voterSets"][0][0].clone();
    let expected = revision(status);
    let request = control.path().join("membership.json");
    let change = json!({"UpdateEndpoints": {
        "identity": {"installation_id": leader.cli(&control, &["join-token","material"]).await["installationId"],
            "node_id": leader_id, "incarnation": 1, "epoch": 1},
        "endpoints": {"replication": [format!("127.0.0.1:{raft}")],
            "enrolment": [leader.enrolment.unwrap().to_string()], "api": leader.address.to_string()},
        "leaf_spki": null
    }});
    let operation = Uuid::new_v4().to_string();
    std::fs::write(
        &request,
        json!({"action":"prepare","expectedRevision":expected,"change":change}).to_string(),
    )
    .unwrap();
    let args = [
        "node",
        "membership",
        request.to_str().unwrap(),
        "--operation-id",
        &operation,
    ];
    let pending = leader.cli(&control, &args).await;
    std::fs::write(
        &request,
        json!({"action":"withdraw","intentPosition":pending["position"]}).to_string(),
    )
    .unwrap();
    let withdrawn = leader.cli(&control, &args).await;
    assert_eq!(withdrawn["withdrawn"], true);
    assert_eq!(leader.cli(&control, &args).await, withdrawn);
    let mut voters = vec![leader_id];
    let roles = control.path().join("roles.json");
    std::fs::write(&roles, br#"{"control":true,"host":[]}"#).unwrap();
    let mut replicas = Vec::new();
    for host in &hosts {
        let id = join_replication_fixture(&leader, &control, host).await;
        let id = id.as_str();
        voters.push(json!(id));
        let shown = leader.cli(&control, &["node", "show", id]).await;
        let version = shown["version"].as_u64().unwrap().to_string();
        leader
            .cli(
                &control,
                &[
                    "node",
                    "update",
                    id,
                    "--version",
                    &version,
                    "--roles-file",
                    roles.to_str().unwrap(),
                ],
            )
            .await;
        if replicas.is_empty() {
            let voter = voters[0].as_str().unwrap();
            let shown = leader.cli(&control, &["node", "show", voter]).await;
            let endpoint = format!("{}/api/v1/nodes/{voter}", leader.origin());
            let version = format!("\"{}\"", shown["version"]);
            for request in [
                client
                    .patch(&endpoint)
                    .json(&json!({"roles":{"control":false,"host":[]}})),
                client.delete(&endpoint),
            ] {
                let response = request
                    .bearer_auth(token)
                    .header("If-Match", &version)
                    .header("Operation-Id", Uuid::new_v4().to_string())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 409);
                assert_eq!(
                    response.json::<Value>().await.unwrap()["code"],
                    "control_membership_required"
                );
            }
        }
        // Learner admission must commit its Raft address before it can start.
        // The API and enrolment listeners can use the ports they actually bind.
        let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = reservation.local_addr().unwrap();
        let raft = address.port();
        let change = learner_request(host, address).await;
        let expected = revision(control_set(leader.address).await);
        if replicas.is_empty() {
            let mut foreign_pin = change.clone();
            foreign_pin["AddLearner"]["leaf_spki"] = json!([0]);
            let refused = submit(
                leader.address,
                Uuid::new_v4(),
                json!({"action":"prepare","expectedRevision":expected,"change":foreign_pin}),
            )
            .await
            .unwrap();
            assert_eq!(refused.status(), 404);
            let probe = Uuid::new_v4();
            let prepared = submit(
                leader.address,
                probe,
                json!({"action":"prepare","expectedRevision":expected,"change":change}),
            )
            .await
            .unwrap();
            assert_eq!(prepared.status(), 200);
            let prepared: Value = prepared.json().await.unwrap();
            let shown = leader.cli(&control, &["node", "show", id]).await;
            let refused = client
                .patch(format!("{}/api/v1/nodes/{id}", leader.origin()))
                .bearer_auth(token)
                .header("If-Match", format!("\"{}\"", shown["version"]))
                .header("Operation-Id", Uuid::new_v4().to_string())
                .json(&json!({"roles":{"control":false,"host":[]}}))
                .send()
                .await
                .unwrap();
            assert_eq!(refused.status(), 403, "{}", refused.text().await.unwrap());
            assert_eq!(refused.json::<Value>().await.unwrap()["code"], "forbidden");
            let refused = client
                .delete(format!("{}/api/v1/nodes/{id}", leader.origin()))
                .bearer_auth(token)
                .header("If-Match", format!("\"{}\"", shown["version"]))
                .header("Operation-Id", Uuid::new_v4().to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(refused.status(), 403, "{}", refused.text().await.unwrap());
            assert_eq!(refused.json::<Value>().await.unwrap()["code"], "forbidden");
            assert_eq!(leader.cli(&control, &["node", "show", id]).await, shown);
            let cancelled = submit(
                leader.address,
                probe,
                json!({"action":"withdraw","intentPosition":prepared["position"]}),
            )
            .await
            .unwrap();
            assert_eq!(cancelled.status(), 200);
        }
        let op = Uuid::new_v4();
        let prepared = submit(
            leader.address,
            op,
            json!({"action":"prepare","expectedRevision":expected,"change":change}),
        )
        .await
        .unwrap();
        assert_eq!(prepared.status(), 200, "{}", prepared.text().await.unwrap());
        let applied = submit(
            leader.address,
            op,
            json!({"action":"apply","expectedRevision":expected}),
        )
        .await
        .unwrap();
        assert_eq!(applied.status(), 200, "{}", applied.text().await.unwrap());
        let admission: Value = applied.json().await.unwrap();
        let restart_before_catch_up = replicas.is_empty();
        let leader_api = leader.address.port();
        let leader_enrolment = leader.enrolment.unwrap().port();
        if restart_before_catch_up {
            // Persist the verified admission over enrolment TLS before
            // bringing up any Raft listener for the learner.
            let mut member = start_reporting_host(host).await;
            member.kill().await.unwrap();
            let record: Value = serde_json::from_slice(
                &std::fs::read(host.path().join("state/node-enrolment.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(record["checkpoint"]["position"], admission["position"]);
            leader.kill().await;
        }
        drop(reservation);
        let mut daemon = Daemon::from_child(start(host, 0, raft, 0)).await;
        let join = daemon.enrolment.unwrap().port();
        if restart_before_catch_up {
            let learner_api = daemon.address.port();
            assert!(host.local_status().await["lastApplied"].is_null());
            daemon.kill().await;
            daemon = Daemon::from_child(start(host, learner_api, raft, join)).await;
            assert!(host.local_status().await["lastApplied"].is_null());
            leader =
                Daemon::from_child(start(&control, leader_api, bound.port(), leader_enrolment))
                    .await;
            timeout(TIMEOUT, async {
                loop {
                    if host.local_status().await["lastApplied"]
                        .as_u64()
                        .is_some_and(|index| {
                            index >= admission["position"]["index"].as_u64().unwrap()
                        })
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("restarted learner did not catch up");
        }
        let expected = revision(control_set(leader.address).await);
        let change = json!({"UpdateEndpoints": {
            "identity": change["AddLearner"]["peer"]["identity"],
            "endpoints": {
                "replication": [format!("127.0.0.1:{raft}")],
                "enrolment": [format!("127.0.0.1:{join}")],
                "api": daemon.address.to_string()
            },
            "leaf_spki": null
        }});
        let op = Uuid::new_v4();
        let staged = submit(
            leader.address,
            op,
            json!({"action":"prepare","expectedRevision":expected,"change":change}),
        )
        .await
        .unwrap();
        assert_eq!(staged.status(), 200, "{}", staged.text().await.unwrap());
        let applied = submit(
            leader.address,
            op,
            json!({"action":"apply","expectedRevision":expected}),
        )
        .await
        .unwrap();
        assert_eq!(applied.status(), 200, "{}", applied.text().await.unwrap());
        replicas.push((daemon, raft, join));
    }

    let follow = |live: Vec<SocketAddr>, op, body: Value| {
        let submit = &submit;
        async move {
            let mut candidates = live.iter().copied().cycle();
            let mut target = candidates.next().unwrap();
            timeout(TIMEOUT, async {
                loop {
                    match submit(target, op, body.clone()).await {
                        Ok(response) if response.status() != 503 => return response,
                        Ok(response) => {
                            let hint = response
                                .headers()
                                .get("canaveral-leader")
                                .and_then(|value| value.to_str().ok())
                                .and_then(|value| value.parse::<SocketAddr>().ok());
                            target = hint
                                .filter(|address| live.contains(address))
                                .unwrap_or_else(|| candidates.next().unwrap());
                        }
                        Err(error) if error.is_connect() || error.is_timeout() => {
                            target = candidates.next().unwrap();
                        }
                        Err(error) => panic!("membership request failed: {error}"),
                    }
                    tokio::time::sleep(Duration::from_millis(70 + seed % 61)).await;
                }
            })
            .await
            .expect("membership request could not reach a verified leader")
        }
    };
    let ca_files: std::collections::BTreeMap<_, _> = std::iter::once((&leader, &control))
        .chain(
            replicas
                .iter()
                .zip(&hosts)
                .map(|((daemon, _, _), work)| (daemon, work)),
        )
        .map(|(daemon, work)| (daemon.address, work.path().join("state/control-ca.json")))
        .collect();
    let finalize = |live: Vec<SocketAddr>, op, expected: Value, mut probe_failure| {
        let control_set = &control_set;
        let follow = &follow;
        let submit = &submit;
        let ca_files = &ca_files;
        async move {
            let mut committed_archive = false;
            timeout(TIMEOUT, async {
                loop {
                    let current = control_set(live[0]).await;
                    let retry = current["pending"]["jointRevision"]
                        .as_object()
                        .map_or_else(|| expected.clone(), |value| json!(value));
                    let applied = follow(
                        live.clone(),
                        op,
                        json!({"action":"apply","expectedRevision":retry}),
                    )
                    .await;
                    if applied.status() == 200 {
                        assert!(committed_archive, "finalized without a committed archive");
                        break;
                    }
                    let answering: SocketAddr = format!(
                        "{}:{}",
                        applied.url().host_str().unwrap(),
                        applied.url().port().unwrap()
                    )
                    .parse()
                    .unwrap();
                    assert_eq!(applied.status(), 409, "{}", applied.text().await.unwrap());
                    let problem: Value = applied.json().await.unwrap();
                    if problem["code"] == "control_checkpoint_required" {
                        let current = control_set(live[0]).await;
                        let position = &current["pending"]["checkpointRequired"];
                        assert!(position.is_object());
                        let archive = json!({"action":"archive","position":position});
                        if probe_failure {
                            let ca = &ca_files[&answering];
                            let held = ca.with_extension("held");
                            std::fs::rename(ca, &held).unwrap();
                            let refused = submit(answering, op, archive.clone()).await;
                            std::fs::rename(&held, ca).unwrap();
                            let refused = refused.unwrap();
                            assert_eq!(refused.status(), 503);
                            let problem: Value = refused.json().await.unwrap();
                            assert_eq!(problem["code"], "unavailable");
                            assert!(problem["detail"]
                                .as_str()
                                .unwrap()
                                .contains("local_ca_unavailable"));
                            let report = control_set(answering).await;
                            let failure = &report["pending"]["archiveFailure"];
                            assert_eq!(&failure["position"], position);
                            assert_eq!(failure["reason"], "local_ca_unavailable");
                            assert!(!failure["missingSigners"].as_object().unwrap().is_empty());
                            probe_failure = false;
                        }
                        let archived = follow(live.clone(), op, archive.clone()).await;
                        if archived.status() == 200 {
                            let receipt: Value = archived.json().await.unwrap();
                            assert_eq!(&receipt["position"], position);
                            let replay = follow(live.clone(), op, archive).await;
                            assert_eq!(replay.status(), 200, "{}", replay.text().await.unwrap());
                            assert_eq!(replay.json::<Value>().await.unwrap(), receipt);
                            committed_archive = true;
                        } else {
                            assert_eq!(
                                archived.status(),
                                409,
                                "{}",
                                archived.text().await.unwrap()
                            );
                            let problem = archived.json::<Value>().await.unwrap();
                            assert_eq!(problem["code"], "control_checkpoint_required");
                        }
                    } else {
                        assert_eq!(problem["code"], "operation_conflict");
                    }
                    tokio::time::sleep(Duration::from_millis(70 + seed % 61)).await;
                }
            })
            .await
            .expect("voter transition did not finish");
        }
    };
    let mut live = vec![leader.address];
    live.extend(replicas.iter().map(|(daemon, _, _)| daemon.address));
    let expected = revision(control_set(leader.address).await);
    let op = Uuid::new_v4();
    let prepared = follow(
        live.clone(),
        op,
        json!({"action":"prepare","expectedRevision":expected,
        "change":{"Transition":{"voters":voters,"departing":{}}}}),
    )
    .await;
    assert_eq!(prepared.status(), 200, "{}", prepared.text().await.unwrap());
    finalize(live.clone(), op, expected.clone(), true).await;
    let before = control_set(leader.address).await;
    assert!(before["awaitingConfirmation"]
        .as_array()
        .unwrap()
        .iter()
        .any(|host| host["nodeId"] == offline_id));
    let mut returning = start_reporting_host(&offline_host).await;
    let checkpoint_file = offline_host.path().join("state/node-enrolment.json");
    let mut verified: Value =
        serde_json::from_slice(&std::fs::read(&checkpoint_file).unwrap()).unwrap();
    assert_eq!(
        verified["checkpoint"]["voterSets"],
        before["current"]["voterSets"]
    );
    returning.kill().await.unwrap();
    let mut relay_endpoint = None;
    for (follower, _, _) in &replicas {
        timeout(TIMEOUT, async {
            loop {
                let response = submit(
                    follower.address,
                    op,
                    json!({"action":"apply","expectedRevision":expected}),
                )
                .await
                .unwrap();
                let status = response.status();
                let address = response.headers().get("canaveral-leader").cloned();
                if status == 200 {
                    break;
                }
                let problem: Value = response.json().await.unwrap();
                assert_eq!(status, 503, "{problem}");
                match problem["code"].as_str().unwrap() {
                    "control_leader_required" => {
                        let address = address.unwrap().to_str().unwrap().parse().unwrap();
                        assert_ne!(address, follower.address);
                        assert!(live.contains(&address));
                        relay_endpoint = follower.enrolment;
                        break;
                    }
                    "control_quorum_unavailable" => {
                        tokio::time::sleep(Duration::from_millis(100)).await
                    }
                    _ => panic!("unexpected follower response {problem}"),
                }
            }
        })
        .await
        .expect("follower did not verify the leader");
        let organisation = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let member = Uuid::new_v4();
        let create = |addr| {
            client
                .put(format!("http://{addr}/api/v1/organisations/{organisation}"))
                .bearer_auth(token)
                .header("Operation-Id", operation.to_string())
                .json(
                    &json!({"name":"A forwarded organisation","firstOwnerId":member,"setup":null}),
                )
                .send()
        };
        let applied = create(follower.address).await.unwrap();
        assert_eq!(applied.status(), 201, "{}", applied.text().await.unwrap());
        let body = applied.json::<Value>().await.unwrap();
        let replay = create(leader.address).await.unwrap();
        assert_eq!(replay.status(), 201, "{}", replay.text().await.unwrap());
        assert_eq!(replay.json::<Value>().await.unwrap(), body);
    }
    let relay_endpoint = relay_endpoint.expect("no committed follower offered enrolment");
    // Keep the verified trust set and force this report through the follower.
    verified["endpoints"] = json!([relay_endpoint]);
    std::fs::write(&checkpoint_file, serde_json::to_vec(&verified).unwrap()).unwrap();
    let mut reporting_via_follower = start_reporting_host(&offline_host).await;
    reporting_via_follower.kill().await.unwrap();
    if seed & 2 != 0 {
        replicas.swap(0, 1);
    }
    let (mut second, second_raft, second_enrolment) = replicas.pop().unwrap();
    let (survivor, _, _) = replicas.pop().unwrap();
    leader.kill().await;
    second.kill().await;
    let unavailable = submit(
        survivor.address,
        op,
        json!({"action":"apply","expectedRevision":expected}),
    )
    .await
    .unwrap();
    assert_eq!(unavailable.status(), 503);
    assert_eq!(
        unavailable.json::<Value>().await.unwrap()["code"],
        "control_quorum_unavailable"
    );
    let host = &hosts[if seed & 2 != 0 { 0 } else { 1 }];
    second = Daemon::from_child(start(
        host,
        second.address.port(),
        second_raft,
        second_enrolment,
    ))
    .await;
    timeout(TIMEOUT, async {
        loop {
            let response = client
                .get(format!("{}/api/v1/installation", survivor.origin()))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            if response.status() == 200 {
                break;
            }
            assert_eq!(response.status(), 503, "{}", response.text().await.unwrap());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("restarting the second voter did not restore quorum");
    leader = Daemon::from_child(start(
        &control,
        leader.address.port(),
        raft,
        leader.enrolment.unwrap().port(),
    ))
    .await;
    timeout(TIMEOUT, async {
        loop {
            let response = client
                .get(format!("{}/api/v1/installation", leader.origin()))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            if response.status() == 200 {
                break;
            }
            assert_eq!(response.status(), 503, "{}", response.text().await.unwrap());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the original leader could not reopen the committed replica");
    leader.kill().await;
    let active = timeout(TIMEOUT, async {
        loop {
            let response = submit(
                survivor.address,
                op,
                json!({"action":"apply","expectedRevision":expected}),
            )
            .await
            .unwrap();
            if response.status() == 200 {
                break survivor.address;
            }
            if let Some(address) = response.headers().get("canaveral-leader") {
                let address: SocketAddr = address.to_str().unwrap().parse().unwrap();
                if address == second.address {
                    break address;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("no live control leader");
    let get = |relative: &str| {
        client
            .get(format!("http://{active}/api/v1{relative}"))
            .bearer_auth(token)
            .send()
    };
    let retired = voters[0].as_str().unwrap();
    let before = revision(control_set(active).await);
    let live = vec![active, survivor.address, second.address];
    let demotion = Uuid::new_v4();
    let departure = json!({"Transition":{"voters":&voters[1..],
        "departing":{(retired):{"RetainLearner":{"keep_ca":false}}}}});
    let prepared = follow(
        live.clone(),
        demotion,
        json!({"action":"prepare","expectedRevision":before,"change":departure}),
    )
    .await;
    assert_eq!(prepared.status(), 200, "{}", prepared.text().await.unwrap());
    finalize(live, demotion, before, false).await;
    let node: Value = get(&format!("/nodes/{retired}"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(node["cluster"]["roles"]["control"], false);
    assert_eq!(node["cluster"]["controlCa"], Value::Null);
    let material: Value = get("/installation/join-material")
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let status: Value = get("/installation/control-set")
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["progress"]
        .as_array()
        .unwrap()
        .iter()
        .any(|peer| peer["nodeId"] == retired));
    let delete_retired = || {
        client
            .delete(format!("http://{active}/api/v1/nodes/{retired}"))
            .bearer_auth(token)
            .header("If-Match", format!("\"{}\"", node["version"]))
            .header("Operation-Id", Uuid::new_v4().to_string())
            .send()
    };
    let refused = delete_retired().await.unwrap();
    assert_eq!(refused.status(), 409);
    let problem: Value = refused.json().await.unwrap();
    assert_eq!(problem["code"], "control_membership_required");
    assert!(problem["detail"]
        .as_str()
        .unwrap()
        .contains("Remove the learner"));
    let active_daemon = if active == survivor.address {
        &survivor
    } else {
        &second
    };
    let replacement = WorkingDirectory::new();
    let mut local_session = session.clone();
    local_session["origin"] = json!(active_daemon.origin());
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&replacement.session)
        .unwrap()
        .write_all(&serde_json::to_vec(&local_session).unwrap())
        .unwrap();
    let offer = active_daemon
        .cli(&replacement, &["join-token", "create"])
        .await;
    let offer_file = replacement.path().join("offer");
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&offer_file)
        .unwrap()
        .write_all(offer["joinString"].as_str().unwrap().as_bytes())
        .unwrap();
    let join_replacement = || {
        let mut command = Command::new(BIN);
        command
            .args(["--output", "json", "join", "--state-dir"])
            .arg(replacement.path().join("state"))
            .arg("--offer-file")
            .arg(&offer_file)
            .args(["--node-id", retired, "--previous-incarnation", "1"])
            .kill_on_drop(true);
        command
    };
    let refused = timeout(TIMEOUT, join_replacement().output())
        .await
        .unwrap()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&refused.stderr).unwrap()["code"],
        "invalid_credentials"
    );
    let expected = revision(status);
    let remove = Uuid::new_v4();
    let change = json!({"RemoveLearner":{"identity":{"installation_id":material["installationId"],
        "node_id":retired,"incarnation":1,"epoch":1}}});
    let prepared = submit(
        active,
        remove,
        json!({"action":"prepare","expectedRevision":expected,"change":change}),
    )
    .await
    .unwrap();
    assert_eq!(prepared.status(), 200, "{}", prepared.text().await.unwrap());
    let applied = submit(
        active,
        remove,
        json!({"action":"apply","expectedRevision":expected}),
    )
    .await
    .unwrap();
    assert_eq!(applied.status(), 200, "{}", applied.text().await.unwrap());
    let status: Value = get("/installation/control-set")
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["progress"]
        .as_array()
        .unwrap()
        .iter()
        .all(|peer| peer["nodeId"] != retired));
    assert_eq!(delete_retired().await.unwrap().status(), 204);
    let joined = timeout(TIMEOUT, join_replacement().output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        joined.status.success(),
        "replacement enrolment failed: {}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let replacement: Value = serde_json::from_slice(&joined.stdout).unwrap();
    assert_eq!(replacement["nodeId"], retired);
    assert_eq!(replacement["incarnation"], 2);
    second.stop("-TERM").await;
    survivor.stop("-TERM").await;
    eprintln!(
        "three-daemon growth and quorum fencing: {:?}",
        started.elapsed()
    );
}

// Runs only while the control daemon is stopped.
async fn open_fixture_replica(control: &WorkingDirectory) -> canaveral_store::SqliteStore {
    use canaveral_store::{
        replication::{MemoryNetwork, PeerIdentity, ReplicationOptions, TokioClock},
        SqliteStore, StoreMarker,
    };
    let path = control.path().join("state");
    let marker: Value =
        serde_json::from_slice(&std::fs::read(path.join("identity.json")).unwrap()).unwrap();
    let id = |key| marker[key].as_str().unwrap().parse().unwrap();
    let local = StoreMarker {
        installation_id: id("installationId"),
        node_id: id("nodeId"),
        epoch: marker["epoch"].as_u64().unwrap(),
    };
    let transport = MemoryNetwork::new(0, std::sync::Arc::new(TokioClock))
        .attach(PeerIdentity::from_marker(local, 1))
        .unwrap();
    let mut options = ReplicationOptions::new(transport);
    options.membership_domain_effect = Some(std::sync::Arc::new(canaverald::ControlDomainEffect));
    let store = SqliteStore::open_replicated(path.join("store/state.sqlite3"), local, options)
        .await
        .unwrap();
    timeout(TIMEOUT, async {
        loop {
            if store
                .read_control_snapshot()
                .await
                .is_ok_and(|state| state.is_some())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("fixture voter failed to recover quorum");
    store
}

// Stage a real intent without changing the voter set.
async fn prepare_fixture_learner(
    control: &WorkingDirectory,
    change: Value,
) -> canaveral_store::replication::MembershipIntent {
    use canaveral_store::replication::MembershipIntent;
    let store = open_fixture_replica(control).await;
    let revision = store
        .read_control_snapshot()
        .await
        .unwrap()
        .unwrap()
        .membership;
    let intent = MembershipIntent {
        operation_id: Uuid::new_v4(),
        expected_revision: revision,
        change: serde_json::from_value(change).unwrap(),
    };
    store.prepare_membership(intent.clone()).await.unwrap();
    store.shutdown().await.unwrap();
    intent
}

#[tokio::test]
async fn joined_daemon_reports_over_mtls_and_survives_restart() {
    let control = WorkingDirectory::new();
    let member = WorkingDirectory::new();
    let replication = replication_address();
    let start_control = |port: u16, enrolment: u16| {
        Daemon::command(&control, port)
            .args([
                "--replication-bind",
                &replication.to_string(),
                "--enrolment-bind",
                &format!("127.0.0.1:{enrolment}"),
                "--node-certificate-seconds",
                "600",
            ])
            .spawn()
            .unwrap()
    };
    let mut daemon = Daemon::from_child(start_control(0, 0)).await;
    daemon.login(&control).await;
    let endpoint = daemon.enrolment.unwrap().to_string();
    let advertised = daemon.cli(&control, &["join-token", "material"]).await;
    assert_eq!(advertised["endpoints"], json!([endpoint]));
    let nodes = daemon.cli(&control, &["node", "list"]).await;
    let local = &nodes["items"][0];
    assert!(local["cluster"]["identity"]["enrolmentPublicKey"].is_string());
    let local_id = local["id"].as_str().unwrap();
    let version = local["version"].as_u64().unwrap().to_string();
    let renamed = daemon
        .cli(
            &control,
            &[
                "node",
                "update",
                local_id,
                "--version",
                &version,
                "--name",
                "Control fixture",
            ],
        )
        .await;
    assert_eq!(renamed["name"], "Control fixture");
    let version = renamed["version"].as_u64().unwrap().to_string();
    let identity = daemon
        .cli(
            &control,
            &[
                "node",
                "identity",
                local_id,
                "--version",
                &version,
                "--mesh-public-key",
                "control-fixture-mesh",
                "--endpoint",
                &endpoint,
            ],
        )
        .await;
    assert_eq!(
        identity["cluster"]["identity"]["endpoints"],
        json!([endpoint])
    );
    let usage = daemon.cli(&control, &["node", "usage", local_id]).await;
    assert_eq!(
        usage["ledgerRevision"],
        identity["cluster"]["ledgerRevision"]
    );
    assert_eq!(usage["permanent"]["free"], usage["permanent"]["configured"]);
    let material = daemon.cli(&control, &["join-token", "material"]).await;
    assert_eq!(material["endpoints"], json!([endpoint]));
    assert_eq!(
        material["authorities"],
        json!([identity["cluster"]["controlCa"]])
    );

    let defaults = daemon.cli(&control, &["node-defaults", "show"]).await;
    let roles = control.path().join("roles.json");
    let budgets = control.path().join("budgets.json");
    std::fs::write(&roles, defaults["roles"].to_string()).unwrap();
    std::fs::write(&budgets, defaults["budgets"].to_string()).unwrap();
    let version = defaults["version"].as_u64().unwrap().to_string();
    let updated = daemon
        .cli(
            &control,
            &[
                "node-defaults",
                "update",
                "--version",
                &version,
                "--roles-file",
                roles.to_str().unwrap(),
                "--budgets-file",
                budgets.to_str().unwrap(),
            ],
        )
        .await;
    assert_eq!(updated["roles"], defaults["roles"]);
    assert_eq!(updated["budgets"], defaults["budgets"]);

    let revoked = daemon
        .cli(&control, &["join-token", "create", "--endpoint", &endpoint])
        .await;
    let token_id = revoked["joinToken"]["id"].as_str().unwrap();
    let version = revoked["joinToken"]["version"]
        .as_u64()
        .unwrap()
        .to_string();
    daemon
        .cli(
            &control,
            &["join-token", "revoke", token_id, "--version", &version],
        )
        .await;
    let revoked_list = daemon.cli(&control, &["join-token", "list"]).await;
    assert_eq!(revoked_list["items"][0]["state"], "revoked");
    let offer = daemon.cli(&control, &["join-token", "create"]).await;
    let state = member.path().join("state");
    let offer_path = member.path().join("offer");
    use base64::{
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
        Engine,
    };
    let text = offer["joinString"].as_str().unwrap();
    let mut wrong_bundle: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(text.strip_prefix("cnv1.").unwrap())
            .unwrap(),
    )
    .unwrap();
    let secret = wrong_bundle["token"].as_str().unwrap().to_owned();
    let key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::default();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    let bogus = ca.self_signed(&key).unwrap();
    let bogus =
        canaveral_domain::PublicControlCa::from_base64(&STANDARD.encode(bogus.der())).unwrap();
    wrong_bundle["authorities"] = json!([bogus]);
    let wrong = format!(
        "cnv1.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&wrong_bundle).unwrap())
    );
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&offer_path)
        .unwrap()
        .write_all(wrong.as_bytes())
        .unwrap();
    let join = || {
        let mut command = Command::new(BIN);
        command
            .args(["join", "--output", "json", "--state-dir"])
            .arg(&state)
            .arg("--offer-file")
            .arg(&offer_path)
            .kill_on_drop(true);
        command
    };
    let refused = timeout(TIMEOUT, join().output()).await.unwrap().unwrap();
    assert!(!refused.status.success() && refused.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&refused.stderr).contains(&secret));
    let identity_path = state.join("node-enrolment.json");
    let pending_file = std::fs::read_to_string(&identity_path).unwrap();
    assert!(!pending_file.contains(&secret));
    let pending: Value = serde_json::from_str(&pending_file).unwrap();
    assert_eq!(pending["phase"]["state"], "pending");
    let list = daemon.cli(&control, &["join-token", "list"]).await;
    assert!(list["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| { entry["id"] == offer["joinToken"]["id"] && entry["state"] == "available" }));
    std::fs::write(&offer_path, text).unwrap();
    let joined = timeout(TIMEOUT, join().output()).await.unwrap().unwrap();
    assert!(
        joined.status.success(),
        "join failed: {}",
        String::from_utf8_lossy(&joined.stderr)
    );
    assert!(!String::from_utf8_lossy(&joined.stdout).contains(&secret));
    assert!(!String::from_utf8_lossy(&joined.stderr).contains(&secret));
    let identity: Value = serde_json::from_slice(&joined.stdout).unwrap();
    assert_eq!(identity["nodeId"], pending["node_id"]);
    assert!(!state.join("store").exists());
    assert_eq!(
        std::fs::metadata(state.join("node-enrolment.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let node_id = identity["nodeId"].as_str().unwrap();
    let record = daemon.cli(&control, &["node", "show", node_id]).await;
    assert_eq!(record["cluster"]["state"], "active");
    assert_eq!(record["cluster"]["incarnation"], 1);
    assert_eq!(record["cluster"]["roles"]["control"], false);
    assert!(record["cluster"]["identity"]["enrolmentPublicKey"].is_string());
    let control_set = daemon.cli(&control, &["node", "control-set"]).await;
    assert_eq!(
        control_set["awaitingConfirmation"],
        json!([{"nodeId": node_id, "lastConfirmed": null}]),
    );

    // Reconstruct the joining machine's durable state just before it receives
    // the certificate. The control process has committed activation already.
    let api_port = daemon.address.port();
    let enrolment_port = daemon.enrolment.unwrap().port();
    daemon.kill().await;
    std::fs::write(&identity_path, pending_file).unwrap();
    daemon = Daemon::from_child(start_control(api_port, enrolment_port)).await;
    let recovered = timeout(TIMEOUT, join().output()).await.unwrap().unwrap();
    assert!(recovered.status.success(), "join recovery failed");
    assert!(!String::from_utf8_lossy(&recovered.stdout).contains(&secret));
    assert!(!String::from_utf8_lossy(&recovered.stderr).contains(&secret));
    let recovered: Value = serde_json::from_slice(&recovered.stdout).unwrap();
    assert_eq!(recovered["nodeId"], node_id);
    let after_recovery = daemon.cli(&control, &["node", "show", node_id]).await;
    assert_eq!(after_recovery["version"], record["version"]);
    assert_eq!(
        after_recovery["cluster"]["identity"],
        record["cluster"]["identity"]
    );

    let mut staged_position = None;
    let learner = WorkingDirectory::new();
    let learner_address = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    for round in 0..3 {
        if round == 1 {
            let learner_id = join_replication_fixture(&daemon, &control, &learner).await;
            let shown = daemon.cli(&control, &["node", "show", &learner_id]).await;
            let version = shown["version"].as_u64().unwrap().to_string();
            std::fs::write(&roles, br#"{"control":true,"host":[]}"#).unwrap();
            daemon
                .cli(
                    &control,
                    &[
                        "node",
                        "update",
                        &learner_id,
                        "--version",
                        &version,
                        "--roles-file",
                        roles.to_str().unwrap(),
                    ],
                )
                .await;
            let change = learner_request(&learner, learner_address.local_addr().unwrap()).await;
            let api_port = daemon.address.port();
            let enrolment_port = daemon.enrolment.unwrap().port();
            daemon.stop("-TERM").await;
            let intent = prepare_fixture_learner(&control, change).await;
            daemon = Daemon::from_child(start_control(api_port, enrolment_port)).await;
            let status = daemon.cli(&control, &["node", "control-set"]).await;
            assert_eq!(
                status["pending"]["operationId"],
                intent.operation_id.to_string()
            );
            assert_eq!(status["pending"]["kind"], "add_learner");
            assert!(status["pending"]["jointRevision"].is_null());
            daemon.kill().await;
            let store = open_fixture_replica(&control).await;
            let receipt = store
                .apply_membership(intent.operation_id, intent.expected_revision)
                .await
                .unwrap();
            staged_position = Some(receipt.position.index);
            store.shutdown().await.unwrap();
            daemon = Daemon::from_child(start_control(api_port, enrolment_port)).await;
        }
        let mut child = Daemon::command(&member, 0).spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        timeout(TIMEOUT, async {
            let mut messages = BufReader::new(stderr).lines();
            while let Some(line) = messages.next_line().await.unwrap() {
                let log: Value = serde_json::from_str(&line).unwrap();
                if log["fields"]["message"] == "node inventory contact established" {
                    return;
                }
            }
            panic!("joined daemon did not report inventory");
        })
        .await
        .expect("joined daemon did not establish authenticated contact");
        let control_set = daemon.cli(&control, &["node", "control-set"]).await;
        if round == 1 {
            let awaiting = control_set["awaitingConfirmation"].as_array().unwrap();
            assert_eq!(awaiting.len(), 1);
            assert_eq!(awaiting[0]["nodeId"], node_id);
            assert!(
                awaiting[0]["lastConfirmed"]["index"].as_u64().unwrap() < staged_position.unwrap()
            );
            let member: Value =
                serde_json::from_slice(&std::fs::read(&identity_path).unwrap()).unwrap();
            assert_eq!(
                member["checkpoint"]["position"]["index"],
                staged_position.unwrap()
            );
        } else {
            assert_eq!(control_set["awaitingConfirmation"], json!([]));
        }
        let confirmed = daemon.cli(&control, &["node", "show", node_id]).await;
        if round != 1 {
            assert_eq!(
                confirmed["cluster"]["controlSetConfirmation"],
                control_set["current"]
            );
        }
        let pid = child.id().unwrap().to_string();
        assert!(Command::new("/bin/kill")
            .args(["-TERM", &pid])
            .status()
            .await
            .unwrap()
            .success());
        assert!(timeout(TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
    let final_record = daemon.cli(&control, &["node", "show", node_id]).await;
    let version = final_record["version"].as_u64().unwrap().to_string();
    daemon
        .cli(
            &control,
            &["node", "remove", node_id, "--version", &version],
        )
        .await;
    let removed = daemon.cli(&control, &["node", "show", node_id]).await;
    assert_eq!(removed["cluster"]["state"], "removed");
    daemon.stop("-TERM").await;
}

#[tokio::test]
async fn daemon_configuration_applies_transport_limits() {
    let work = WorkingDirectory::new();
    for (name, value) in [
        ("max_connections", 0),
        ("max_connections_per_prefix", 0),
        ("max_watch_streams", 0),
        ("max_watches_per_principal", 0),
        ("watch_ping_seconds", 0),
        ("watch_missed_pongs", 0),
    ] {
        for from_file in [true, false] {
            let config = if from_file {
                json!({name: value})
            } else {
                json!({})
            };
            std::fs::write(&work.config, config.to_string()).unwrap();
            let mut command = Daemon::command(&work, 0);
            if !from_file {
                command.args([format!("--{}", name.replace('_', "-")), value.to_string()]);
            }
            let output = timeout(TIMEOUT, command.output()).await.unwrap().unwrap();
            assert!(!output.status.success(), "{name} from_file={from_file}");
            let diagnostic: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert!(
                diagnostic
                    .to_string()
                    .contains("invalid connection, stream or request limits"),
                "{name} from_file={from_file}"
            );
        }
    }
}

#[tokio::test]
async fn enrolment_configuration_rejects_bad_intervals() {
    let work = WorkingDirectory::new();
    for (name, diagnostic) in [
        (
            "node_certificate_seconds",
            "invalid node certificate lifetime",
        ),
        (
            "node_renew_before_seconds",
            "invalid node certificate renewal interval",
        ),
    ] {
        for from_file in [true, false] {
            std::fs::write(
                &work.config,
                if from_file {
                    json!({name: 0})
                } else {
                    json!({})
                }
                .to_string(),
            )
            .unwrap();
            let mut command = Daemon::command(&work, 0);
            if !from_file {
                command.args([format!("--{}", name.replace('_', "-")), "0".into()]);
            }
            let output = timeout(TIMEOUT, command.output()).await.unwrap().unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
        }
    }
}

#[tokio::test]
async fn enrolment_advertisement_requires_a_concrete_address() {
    let work = WorkingDirectory::new();
    let result = timeout(
        TIMEOUT,
        Daemon::command(&work, 0)
            .args(["--api-advertise", "127.0.0.1:0"])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains(
        "advertised API address requires a control listener and a concrete address and port"
    ));
    for (advertise, bind) in [
        ("127.0.0.1:1000", None),
        ("127.0.0.1:0", Some("127.0.0.1:0")),
    ] {
        let mut command = Daemon::command(&work, 0);
        command.args(["--enrolment-advertise", advertise]);
        if let Some(bind) = bind {
            command.args(["--enrolment-bind", bind]);
        }
        let output = timeout(TIMEOUT, command.output()).await.unwrap().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("advertised enrolment requires a listener and a concrete address and port"));
    }
}

#[tokio::test]
async fn enrolment_bind_failure_keeps_control_plane_ready() {
    let work = WorkingDirectory::new();
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = taken.local_addr().unwrap();
    let child = Daemon::command(&work, 0)
        .args(["--enrolment-bind", &address.to_string()])
        .spawn()
        .unwrap();
    let mut daemon = Daemon::from_child(child).await;
    daemon.login(&work).await;
    assert!(daemon.cli(&work, &["node", "list"]).await["items"][0]["id"].is_string());
    drop(taken);
    timeout(TIMEOUT, async {
        loop {
            if tokio::net::TcpStream::connect(address).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("enrolment never rebound its listener");
    daemon.stop("-TERM").await;
}
