use crate::{local, local_cli::Failure, private_file};
use canaveral_domain::{Actor, CredentialKind, Query, QueryKind, Store, View};
use canaveral_store::SqliteStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, File, TryLockError},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const STORE_FILE: &str = "state.sqlite3";
const REPORT_FILE: &str = "status.json";
const LOCK_FILE: &str = "status.lock";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    state_directory: PathBuf,
    reported_at: u64,
    schema_version: Option<u32>,
    last_applied: Option<u64>,
    snapshot_build_failures: Option<u32>,
    snapshot_last_index: Option<u64>,
    raft_running: Option<bool>,
    #[serde(default)]
    member: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    installation_name: Option<String>,
}

pub(crate) struct Monitor {
    state_directory: PathBuf,
    report_file: PathBuf,
    _lock: File,
}

impl Monitor {
    pub fn start(state_directory: &Path, runtime: &Path) -> Result<Self, Failure> {
        let state_directory = state_directory
            .canonicalize()
            .map_err(|_| local("could not resolve the state directory"))?;
        private_file::private_dir(runtime)
            .map_err(|_| local("could not create runtime directory"))?;
        let lock = private_file::open_private(&runtime.join(LOCK_FILE), true)
            .map_err(|_| local("could not open the local diagnostic status lock"))?;
        lock.try_lock()
            .map_err(|_| local("the runtime directory is already in use"))?;
        let report_file = runtime.join(REPORT_FILE);
        private_file::remove(&report_file)
            .map_err(|_| local("could not clear the previous daemon status report"))?;
        crate::node_enrolment::mesh::clear_status(runtime)?;
        Ok(Self {
            state_directory,
            report_file,
            _lock: lock,
        })
    }

    pub async fn run(&self, store: &SqliteStore, setup_file: Option<&Path>) {
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut stopped_logged = false;
        let mut failed_logged = false;
        loop {
            timer.tick().await;
            let health = store.health().await.ok();
            let running = health.as_ref().map(|health| health.raft_running);
            if running == Some(false) && !stopped_logged {
                tracing::error!("local Raft has stopped");
                stopped_logged = true;
            }
            let installation_name = if running == Some(true) {
                installation_status(store, setup_file).await
            } else {
                None
            };
            let report = Report {
                state_directory: self.state_directory.clone(),
                reported_at: now(),
                schema_version: health.as_ref().map(|health| health.schema_version),
                last_applied: health.as_ref().and_then(|health| health.last_applied),
                snapshot_build_failures: health
                    .as_ref()
                    .map(|health| health.snapshot_build_failures),
                snapshot_last_index: health.and_then(|health| health.snapshot_last_index),
                raft_running: running,
                member: false,
                installation_name,
            };
            if self.write_report(&report).is_err() && !failed_logged {
                tracing::warn!("could not update the local store status report");
                failed_logged = true;
            }
        }
    }

    pub async fn run_member(&self) {
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut report = Report {
            state_directory: self.state_directory.clone(),
            reported_at: 0,
            schema_version: None,
            last_applied: None,
            snapshot_build_failures: None,
            snapshot_last_index: None,
            raft_running: None,
            member: true,
            installation_name: None,
        };
        loop {
            timer.tick().await;
            report.reported_at = now();
            let _ = self.write_report(&report);
        }
    }

    fn write_report(&self, report: &Report) -> Result<(), ()> {
        let bytes = serde_json::to_vec(report).map_err(|_| ())?;
        private_file::write(&self.report_file, &bytes, true).map_err(|_| ())
    }
}

pub(crate) fn store_path(state: &Path) -> Result<PathBuf, Failure> {
    for suffix in ["", "-wal", "-shm", "-journal", "-lock"] {
        match fs::symlink_metadata(state.join(format!("{STORE_FILE}{suffix}"))) {
            Ok(_) => return Err(local(
                "old flat-layout store in state directory: use a new --state-dir for a fresh installation or reopen this state with the earlier daemon",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(local("could not check for an old flat-layout store")),
        }
    }
    let directory = state.join("store");
    match fs::symlink_metadata(&directory) {
        Ok(metadata)
            if metadata.is_dir()
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.mode() & 0o777 == 0o700 => {}
        Ok(_) => {
            return Err(local(
                "store directory must be owned by this user with mode 0700",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(local("could not inspect the store directory")),
    }
    Ok(directory.join(STORE_FILE))
}

pub(crate) fn inspect(state: &Path, runtime: &Path) -> Result<Value, Failure> {
    let path = store_path(state)?;
    let (main_size, sqlite_format, header_schema) = match private_file::open_private(&path, false) {
        Ok(mut file) => {
            let size = file
                .metadata()
                .map_err(|_| local("could not inspect the store file"))?
                .len();
            let mut header = [0; 100];
            if file.read_exact(&mut header).is_ok() && &header[..16] == b"SQLite format 3\0" {
                let schema =
                    u32::from_be_bytes(header[60..64].try_into().expect("SQLite header field"));
                (Some(size), Some(header[19]), Some(schema))
            } else {
                (Some(size), None, None)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (None, None, None),
        Err(_) => return Err(local("could not open the local store file")),
    };
    let mut size = main_size.unwrap_or_default();
    if main_size.is_some() {
        for suffix in ["-wal", "-journal", "-shm"] {
            match fs::symlink_metadata(path.with_file_name(format!("{STORE_FILE}{suffix}"))) {
                Ok(metadata) if metadata.is_file() => size = size.saturating_add(metadata.len()),
                Ok(_) => return Err(local("invalid local store sidecar")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(local("could not inspect a local store sidecar")),
            }
        }
    }

    let report: Option<Report> = match private_file::read(&runtime.join(REPORT_FILE)) {
        Ok(report) => {
            let report: Report = serde_json::from_str(&report)
                .map_err(|_| local("invalid local store status report"))?;
            let matches = state
                .canonicalize()
                .is_ok_and(|state| report.state_directory == state);
            (matches && (main_size.is_some() || report.member)).then_some(report)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(local("could not read local store status report")),
    };
    let daemon_running = match private_file::open_private(&runtime.join(LOCK_FILE), false) {
        Ok(file) => match file.try_lock() {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(_)) => {
                return Err(local("could not inspect the local status lock"))
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return Err(local("could not read the local status lock")),
    };
    let daemon_running = daemon_running && report.is_some();
    let live = daemon_running
        && report
            .as_ref()
            .is_some_and(|report| now().saturating_sub(report.reported_at) < 10);
    let mut status = json!({
        "storePresent": main_size.is_some(),
        "schemaVersion": report.as_ref().and_then(|report| report.schema_version).or(header_schema),
        "formatVersion": sqlite_format,
        "sizeBytes": size,
        "lastApplied": report.as_ref().and_then(|report| report.last_applied),
        "snapshotBuildFailures": report.as_ref().filter(|_| live).and_then(|report| report.snapshot_build_failures),
        "snapshotLastIndex": report.as_ref().filter(|_| live).and_then(|report| report.snapshot_last_index),
        "observedAt": report.as_ref().map(|report| report.reported_at),
        "daemonRunning": daemon_running,
        "raftRunning": report.as_ref().filter(|_| live).and_then(|report| report.raft_running),
        "mesh": crate::node_enrolment::mesh::status(runtime, state, live),
    });
    if let Some(name) = report
        .filter(|_| live)
        .and_then(|report| report.installation_name)
    {
        status["installationName"] = json!(name);
    }
    Ok(status)
}

async fn installation_status(store: &SqliteStore, setup_file: Option<&Path>) -> Option<String> {
    let candidate = setup_file.and_then(|path| {
        let token = private_file::read(path).ok()?;
        let verifier = CredentialKind::Setup.verifier(&token).ok()?;
        Some((path, token, verifier))
    });
    let setup = candidate.as_ref().map(|(_, _, verifier)| *verifier);
    let read = store.read(Query {
        actor: Actor::Internal,
        kind: QueryKind::LocalInstallationStatus { setup },
        at: now(),
    });
    let snapshot = tokio::time::timeout(Duration::from_secs(1), read)
        .await
        .ok()?
        .ok()?
        .ok()?;
    let View::LocalInstallationStatus { name, setup_active } = snapshot.value else {
        return None;
    };
    if !setup_active {
        if let Some((path, token, _)) = candidate {
            if private_file::read(path).is_ok_and(|current| current == token) {
                let _ = private_file::remove_durable(path);
            }
        }
    }
    Some(name)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
