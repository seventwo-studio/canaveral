//! Tests that spawn processes. They live in their own binary: a fork holds
//! duplicates of every descriptor until it execs, which would make the
//! descriptor-sensitive unit tests depend on unrelated tests' timing.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use canaveral_storage::{
    Confinement, ConsumerId, CopyId, Exposure, Floors, Identity, Limits, LocalVolumes, Outcome,
    ProofId, Refusal, Request, StopAttestation, VolumeId, VolumeState,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use uuid::Uuid;

const LIMITS: Limits = Limits {
    max_volumes: 8,
    max_receipts: 64,
    max_logical_bytes: 64 * 1024 * 1024,
};
const NO: &Floors = &Floors::unplaced();
const BLOCK: u64 = 4096;

fn sequence(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn id(epoch: u64) -> Identity {
    Identity {
        volume: VolumeId::try_from(Uuid::from_u128(1)).unwrap(),
        copy: CopyId::try_from(Uuid::from_u128(2)).unwrap(),
        generation: sequence(1),
        epoch: sequence(epoch),
        consumer: ConsumerId::try_from(Uuid::from_u128(10 + u128::from(epoch))).unwrap(),
    }
}

fn req(operation: u64, epoch: u64) -> Request {
    Request {
        operation: sequence(operation),
        identity: id(epoch),
    }
}

fn fixture() -> (tempfile::TempDir, PathBuf, LocalVolumes) {
    #[cfg(target_os = "linux")]
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    #[cfg(target_os = "macos")]
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let engine = LocalVolumes::open(&path, LIMITS, NO).unwrap();
    assert!(matches!(
        engine.provision(req(1, 1), 8 * BLOCK, NO).unwrap(),
        Outcome::Provisioned(..)
    ));
    (dir, path, engine)
}

fn state(engine: &LocalVolumes) -> VolumeState {
    engine
        .recover(NO)
        .unwrap()
        .into_iter()
        .find(|value| value.identity.is_some())
        .unwrap()
        .state
}

#[test]
fn holder_process() {
    let Some(path) = std::env::var_os("CANAVERAL_TEST_LOCAL_VOLUME_ROOT") else {
        return;
    };
    let engine = LocalVolumes::open(Path::new(&path), LIMITS, NO).unwrap();
    let reply = engine
        .attach(req(2, 2), Exposure::Descriptor(Confinement::OtherUser), NO)
        .unwrap();
    assert!(matches!(reply.outcome, Outcome::Attached(floor) if floor.epoch().get() == 2));
    let _holder = reply.attachment.unwrap();
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "LOCAL VOLUME HELD").unwrap();
    stdout.flush().unwrap();
    std::io::stdin().read_exact(&mut [0]).unwrap();
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn recovery_observes_another_process_and_holds_after_exit() {
    let (_dir, path, _engine) = fixture();
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "holder_process", "--nocapture"])
            .env("CANAVERAL_TEST_LOCAL_VOLUME_ROOT", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let (closed, eof) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if line.unwrap() == "LOCAL VOLUME HELD" {
                let _ = sender.send(());
            }
        }
        let _ = closed.send(());
    });
    let outcome = receiver.recv_timeout(Duration::from_secs(60));
    if outcome.is_err() {
        drop(child);
        reader.join().unwrap();
        panic!("child did not acquire the writer lock: {outcome:?}");
    }
    let restored = LocalVolumes::open(&path, LIMITS, NO).unwrap();
    assert_eq!(state(&restored), VolumeState::AttachedLive);
    let proof = StopAttestation {
        proof: ProofId::try_from(Uuid::from_u128(99)).unwrap(),
        stopped: id(2),
    };
    assert_eq!(
        restored.resolve_detach(req(3, 2), proof, NO).unwrap(),
        Outcome::Refused(Refusal::Busy)
    );
    child.0.stdin.take().unwrap().write_all(&[1]).unwrap();
    eof.recv_timeout(Duration::from_secs(60)).unwrap();
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
    assert_eq!(state(&restored), VolumeState::AttachedUncertain);
    assert!(matches!(
        restored.resolve_detach(req(4, 2), proof, NO).unwrap(),
        Outcome::Resolved(floor) if floor.epoch().get() == 2
    ));
    assert_eq!(state(&restored), VolumeState::Ready);
}

#[test]
#[cfg(target_os = "macos")]
fn darwin_acl_cannot_override_private_mode() {
    let (_dir, path, engine) = fixture();
    let disk = path.join(format!(
        "volume-{}-{}-1",
        Uuid::from_u128(1),
        Uuid::from_u128(2)
    ));
    let status = Command::new("/bin/chmod")
        .args(["+a", "everyone allow write"])
        .arg(&disk)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(state(&engine), VolumeState::OwnershipMismatch);
    let status = Command::new("/bin/chmod")
        .args(["+a", "everyone allow add_file,delete_child"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(matches!(
        engine.recover(NO),
        Err(canaveral_storage::Error::PrivateRoot)
    ));
}
