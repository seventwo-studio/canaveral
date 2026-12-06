use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{symlink, FileExt, PermissionsExt};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const LIMITS: Limits = Limits {
    max_volumes: 8,
    max_receipts: 64,
    max_logical_bytes: 64 * 1024 * 1024,
};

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

fn proof(epoch: u64) -> StopAttestation {
    StopAttestation {
        proof: ProofId::try_from(Uuid::from_u128(99)).unwrap(),
        stopped: id(epoch),
    }
}

fn fixture_with(limits: Limits) -> (tempfile::TempDir, LocalVolumes) {
    let dir = tempfile::tempdir().unwrap();
    // tempfile follows the platform's TMPDIR spelling. The engine requires
    // the caller to supply its canonical absolute spelling on macOS.
    let path = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let engine = LocalVolumes::open(&path, limits).unwrap();
    (dir, engine)
}

fn fixture() -> (tempfile::TempDir, LocalVolumes) {
    fixture_with(LIMITS)
}

fn path(engine: &LocalVolumes) -> PathBuf {
    engine.root.path.join(id(1).name())
}

fn provision(engine: &LocalVolumes) -> Outcome {
    let outcome = engine.provision(req(1, 1), 8 * BLOCK).unwrap();
    assert!(matches!(outcome, Outcome::Provisioned(_)));
    outcome
}

fn attach(engine: &LocalVolumes) -> Attachment {
    let result = engine.attach(req(2, 1)).unwrap();
    assert_eq!(result.outcome, Outcome::Attached);
    result.attachment.unwrap()
}

fn known(engine: &LocalVolumes) -> Option<Observation> {
    engine
        .recover()
        .unwrap()
        .into_iter()
        .find(|value| value.identity.is_some())
}

#[test]
fn operation_replay_and_compaction_are_durable() {
    let (_dir, engine) = fixture();
    let initial = provision(&engine);
    assert_eq!(engine.provision(req(1, 1), 8 * BLOCK).unwrap(), initial);
    assert_eq!(
        engine.provision(req(1, 1), 16 * BLOCK).unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
    let mut handle = attach(&engine);
    let replay = engine.attach(req(2, 1)).unwrap();
    assert_eq!(replay.outcome, Outcome::Attached);
    assert!(replay.attachment.is_none());
    assert_eq!(
        engine.attach(req(2, 2)).unwrap().outcome,
        Outcome::Refused(Refusal::OperationConflict)
    );
    assert_eq!(
        engine.detach(req(3, 1), Some(&mut handle)).unwrap(),
        Outcome::Detached
    );
    assert!(handle.disk().is_none());
    assert_eq!(engine.detach(req(3, 1), None).unwrap(), Outcome::Detached);
    let grown = engine.grow(req(4, 1), 16 * BLOCK).unwrap();
    assert!(matches!(grown, Outcome::Grown(_)));
    assert_eq!(engine.grow(req(4, 1), 16 * BLOCK).unwrap(), grown);
    let observed = engine.observe(req(5, 1)).unwrap();
    assert!(matches!(
        observed,
        Outcome::Observed(Observation {
            state: VolumeState::Ready,
            ..
        })
    ));
    assert_eq!(engine.delete(req(6, 1)).unwrap(), Outcome::Deleted);
    assert_eq!(engine.delete(req(6, 1)).unwrap(), Outcome::Deleted);
    assert_eq!(engine.observe(req(5, 1)).unwrap(), observed);
    assert_eq!(
        engine.compact(req(7, 1), sequence(5)).unwrap(),
        Outcome::Compacted
    );
    let restored = LocalVolumes::open(&engine.root.path, LIMITS).unwrap();
    assert_eq!(
        restored.compact(req(7, 1), sequence(5)).unwrap(),
        Outcome::Compacted
    );
    assert_eq!(
        restored.compact(req(8, 1), sequence(8)).unwrap(),
        Outcome::Refused(Refusal::InvalidCompaction)
    );
    assert_eq!(
        restored.provision(req(1, 1), 8 * BLOCK).unwrap(),
        Outcome::Refused(Refusal::OperationRetired)
    );
    assert_eq!(
        restored.provision(req(9, 1), 8 * BLOCK).unwrap(),
        Outcome::Refused(Refusal::Stale)
    );
    assert!(!path(&restored).exists());
}

#[test]
fn crash_at_each_publication_boundary() {
    use Boundary::{Created, Effect, JournalDurable, JournalRenamed, JournalStaged};
    let journal = [JournalStaged, JournalRenamed, JournalDurable];
    for action in [
        Action::Provision(8 * BLOCK),
        Action::Attach,
        Action::Detach,
        Action::Grow(16 * BLOCK),
        Action::Delete,
    ] {
        let mut expected = journal.to_vec();
        if matches!(action, Action::Provision(_)) {
            expected.push(Created);
            expected.extend(journal);
        }
        expected.push(Effect);
        expected.extend(journal);
        for position in 0..=expected.len() {
            let (_dir, engine) = fixture();
            if !matches!(action, Action::Provision(_)) {
                provision(&engine);
            }
            let mut handle = (action == Action::Detach).then(|| attach(&engine));
            engine.trace.borrow_mut().clear();
            if position < expected.len() {
                engine.cut.set(Some(position));
            }
            let result = engine.run(req(3, 1), action, handle.as_mut());
            assert_eq!(
                result.is_err(),
                position < expected.len(),
                "{action:?} at {position}"
            );
            assert_eq!(
                &*engine.trace.borrow(),
                &expected[..(position + 1).min(expected.len())]
            );
            drop(result);
            drop(handle);
            let restored = LocalVolumes::open(&engine.root.path, LIMITS).unwrap();
            let state = known(&restored).map(|observation| observation.state);
            match action {
                Action::Provision(_) if position < 5 => {
                    assert_eq!(state, None, "{position}");
                    if position >= 3 {
                        assert!(restored.recover().unwrap().iter().any(|entry| {
                            entry.state == VolumeState::Unowned
                                && entry.unowned_name.as_deref() == Some(id(1).name().as_bytes())
                        }));
                    }
                }
                Action::Provision(_) => assert_eq!(state, Some(VolumeState::Ready)),
                Action::Attach if position == 0 => assert_eq!(state, Some(VolumeState::Ready)),
                Action::Attach => assert_eq!(state, Some(VolumeState::AttachedUncertain)),
                Action::Detach if position < 5 => {
                    assert_eq!(state, Some(VolumeState::AttachedUncertain))
                }
                Action::Detach => assert_eq!(state, Some(VolumeState::Ready)),
                Action::Grow(_) => {
                    let observed = known(&restored).unwrap();
                    assert_eq!(observed.state, VolumeState::Ready);
                    assert_eq!(
                        observed.usage.unwrap().logical,
                        if position == 0 { 8 * BLOCK } else { 16 * BLOCK }
                    );
                }
                Action::Delete if position == 0 => {
                    assert_eq!(state, Some(VolumeState::Ready));
                    assert!(path(&restored).is_file());
                }
                Action::Delete => {
                    assert_eq!(state, Some(VolumeState::Deleted));
                    assert!(!path(&restored).exists());
                }
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn writer_handoff_preserves_data_and_requires_stop_proof() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut holder = attach(&engine);
    let (fd, canonical) = holder.disk().unwrap();
    assert_eq!(canonical, path(&engine));
    let duplicate = File::from(fd.try_clone_to_owned().unwrap());
    duplicate.write_at(b"volume bytes", BLOCK).unwrap();
    assert_eq!(
        engine.attach(req(3, 2)).unwrap().outcome,
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        engine.delete(req(4, 1)).unwrap(),
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        engine.grow(req(5, 1), 16 * BLOCK).unwrap(),
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        engine.detach(req(6, 1), Some(&mut holder)).unwrap(),
        Outcome::Refused(Refusal::Busy)
    );
    assert_eq!(known(&engine).unwrap().state, VolumeState::AttachedLive);
    drop(duplicate);
    assert_eq!(
        known(&engine).unwrap().state,
        VolumeState::AttachedUncertain
    );
    assert_eq!(
        engine.attach(req(7, 2)).unwrap().outcome,
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        engine.resolve_detach(req(8, 1), proof(2)).unwrap(),
        Outcome::Refused(Refusal::InvalidProof)
    );
    assert_eq!(
        engine.resolve_detach(req(9, 1), proof(1)).unwrap(),
        Outcome::Resolved
    );
    assert_eq!(
        engine.resolve_detach(req(9, 1), proof(1)).unwrap(),
        Outcome::Resolved
    );
    assert_eq!(
        engine.attach(req(10, 1)).unwrap().outcome,
        Outcome::Refused(Refusal::Stale)
    );
    let reply = engine.attach(req(11, 2)).unwrap();
    let mut next = reply.attachment.unwrap();
    let before = std::fs::read(path(&engine)).unwrap();
    assert_eq!(
        &before[BLOCK as usize..BLOCK as usize + 12],
        b"volume bytes"
    );
    assert_eq!(
        engine.detach(req(12, 2), Some(&mut next)).unwrap(),
        Outcome::Detached
    );
    assert_eq!(std::fs::read(path(&engine)).unwrap(), before);
    assert!(engine.attach(req(13, 3)).unwrap().attachment.is_some());
    assert_eq!(
        engine.compact(req(14, 3), sequence(9)).unwrap(),
        Outcome::Compacted
    );
    let restored = LocalVolumes::open(&engine.root.path, LIMITS).unwrap();
    assert_eq!(
        restored.read_recovered().unwrap().entries[0].last_resolution,
        Some(proof(1))
    );
}

#[test]
fn holder_process() {
    let Some(path) = std::env::var_os("CANAVERAL_TEST_LOCAL_VOLUME_ROOT") else {
        return;
    };
    let engine = LocalVolumes::open(Path::new(&path), LIMITS).unwrap();
    let _holder = attach(&engine);
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "LOCAL VOLUME HELD").unwrap();
    stdout.flush().unwrap();
    io::stdin().read_exact(&mut [0]).unwrap();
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
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "local::tests::holder_process", "--nocapture"])
            .env("CANAVERAL_TEST_LOCAL_VOLUME_ROOT", &engine.root.path)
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
    let outcome = receiver.recv_timeout(Duration::from_secs(30));
    if outcome.is_err() {
        drop(child);
        reader.join().unwrap();
        panic!("child did not acquire the writer lock: {outcome:?}");
    }
    let restored = LocalVolumes::open(&engine.root.path, LIMITS).unwrap();
    assert_eq!(known(&restored).unwrap().state, VolumeState::AttachedLive);
    assert_eq!(
        restored.resolve_detach(req(3, 1), proof(1)).unwrap(),
        Outcome::Refused(Refusal::Busy)
    );
    child.0.stdin.take().unwrap().write_all(&[1]).unwrap();
    eof.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(child.0.wait().unwrap().success());
    reader.join().unwrap();
    assert_eq!(
        known(&restored).unwrap().state,
        VolumeState::AttachedUncertain
    );
}

#[test]
fn ownership_substitutions_are_refused() {
    for substitution in ["inode", "symlink", "mode", "hardlink", "marker"] {
        let (_dir, engine) = fixture();
        provision(&engine);
        let path = path(&engine);
        let displaced = path.with_file_name("displaced");
        match substitution {
            "inode" => {
                std::fs::rename(&path, &displaced).unwrap();
                let file = std::fs::File::create(&path).unwrap();
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .unwrap();
                file.set_len(8 * BLOCK).unwrap();
            }
            "symlink" => {
                std::fs::rename(&path, &displaced).unwrap();
                symlink(&displaced, &path).unwrap();
            }
            "mode" => {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap()
            }
            "hardlink" => std::fs::hard_link(&path, &displaced).unwrap(),
            "marker" => {
                rustix::fs::fremovexattr(File::open(&path).unwrap(), crate::disk::MARKER).unwrap()
            }
            _ => unreachable!(),
        }
        assert_eq!(
            known(&engine).unwrap().state,
            VolumeState::OwnershipMismatch,
            "{substitution}"
        );
        assert_eq!(
            engine.attach(req(2, 1)).unwrap().outcome,
            Outcome::Refused(Refusal::Ownership),
            "{substitution}"
        );
        assert_eq!(
            engine.delete(req(3, 1)).unwrap(),
            Outcome::Refused(Refusal::Ownership),
            "{substitution}"
        );
        assert!(path.symlink_metadata().is_ok(), "{substitution}");
    }
}

#[test]
fn unowned_and_missing_are_distinct_and_never_adopted() {
    let (_dir, engine) = fixture();
    let path = path(&engine);
    std::fs::write(&path, b"unowned").unwrap();
    let observed = engine.recover().unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].state, VolumeState::Unowned);
    assert_eq!(
        engine.provision(req(1, 1), 8 * BLOCK).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(
        engine.delete(req(2, 1)).unwrap(),
        Outcome::Refused(Refusal::Missing)
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"unowned");
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        engine.provision(req(3, 1), 8 * BLOCK).unwrap(),
        Outcome::Provisioned(_)
    ));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(known(&engine).unwrap().state, VolumeState::Missing);
    assert_eq!(
        engine.delete(req(4, 1)).unwrap(),
        Outcome::Refused(Refusal::Missing)
    );
}

#[test]
fn sparse_usage_tracks_physical_blocks_and_grow_preserves_bytes() {
    let (_dir, engine) = fixture();
    let Outcome::Provisioned(empty) = engine.provision(req(1, 1), 4 * 1024 * 1024).unwrap() else {
        panic!("not provisioned")
    };
    assert!(empty.allocated <= BLOCK * 4, "{empty:?}");
    let mut holder = attach(&engine);
    let descriptor = File::from(holder.disk().unwrap().0.try_clone_to_owned().unwrap());
    let data: Vec<u8> = (0..BLOCK as usize * 64)
        .map(|index| (index % 251) as u8)
        .collect();
    descriptor.write_all_at(&data, BLOCK).unwrap();
    drop(descriptor);
    assert_eq!(
        engine.detach(req(3, 1), Some(&mut holder)).unwrap(),
        Outcome::Detached
    );
    let used = known(&engine).unwrap().usage.unwrap();
    assert!(used.allocated > empty.allocated, "{used:?}");
    let Outcome::Grown(grown) = engine.grow(req(4, 1), empty.logical * 2).unwrap() else {
        panic!("not grown")
    };
    assert_eq!(grown.logical, empty.logical * 2);
    assert_eq!(grown.allocated, used.allocated);
    let mut read = vec![0; data.len()];
    File::open(path(&engine))
        .unwrap()
        .read_exact_at(&mut read, BLOCK)
        .unwrap();
    assert_eq!(read, data);
    assert_eq!(
        engine.grow(req(5, 1), empty.logical).unwrap(),
        Outcome::Refused(Refusal::Shrink)
    );
}

#[test]
fn limits_and_private_root_are_enforced() {
    let (dir, engine) = fixture_with(Limits {
        max_volumes: 1,
        max_receipts: 5,
        ..LIMITS
    });
    assert!("../escape".parse::<VolumeId>().is_err());
    assert!("00000000-0000-0000-0000-000000000000"
        .parse::<CopyId>()
        .is_err());
    assert!("00000000000000000000000000000001"
        .parse::<VolumeId>()
        .is_err());
    assert!("00000000-0000-0000-0000-00000000000A"
        .parse::<ConsumerId>()
        .is_err());
    assert!(LocalVolumes::open(Path::new("."), LIMITS).is_err());
    assert!(matches!(
        LocalVolumes::open(
            &engine.root.path,
            Limits {
                max_receipts: 0,
                ..LIMITS
            }
        ),
        Err(Error::InvalidLimits)
    ));
    assert_eq!(
        engine.provision(req(1, 1), BLOCK + 1).unwrap(),
        Outcome::Refused(Refusal::InvalidSize)
    );
    assert_eq!(
        engine
            .provision(req(2, 1), LIMITS.max_logical_bytes + BLOCK)
            .unwrap(),
        Outcome::Refused(Refusal::InvalidSize)
    );
    assert!(matches!(
        engine.provision(req(3, 1), BLOCK).unwrap(),
        Outcome::Provisioned(_)
    ));
    let another = Identity {
        copy: Uuid::from_u128(500).try_into().unwrap(),
        ..id(1)
    };
    assert_eq!(
        engine
            .provision(
                Request {
                    operation: sequence(4),
                    identity: another
                },
                BLOCK
            )
            .unwrap(),
        Outcome::Refused(Refusal::Capacity)
    );
    engine.observe(req(5, 1)).unwrap();
    assert!(matches!(
        engine.observe(req(6, 1)),
        Err(Error::ReceiptLimit)
    ));
    assert_eq!(
        engine.compact(req(7, 1), sequence(4)).unwrap(),
        Outcome::Compacted
    );
    assert!(engine.observe(req(8, 1)).is_ok());
    let link = dir.path().join("root-alias");
    symlink(&engine.root.path, &link).unwrap();
    assert!(matches!(
        LocalVolumes::open(&engine.root.path.join("root-alias"), LIMITS),
        Err(Error::PrivateRoot)
    ));
    std::fs::set_permissions(&engine.root.path, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert!(matches!(engine.recover(), Err(Error::PrivateRoot)));
}

#[test]
fn corrupt_journal_is_never_reinitialized() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let path = engine.root.path.join(crate::disk::JOURNAL);
    let mut contents = std::fs::read(&path).unwrap();
    let last = contents.len() - 1;
    contents[last] ^= 1;
    std::fs::write(&path, &contents).unwrap();
    assert!(matches!(
        LocalVolumes::open(&engine.root.path, LIMITS),
        Err(Error::Journal)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), contents);
}

#[test]
fn directory_scan_is_bounded() {
    let (_dir, engine) = fixture();
    for index in 0..=LIMITS.directory_entries() {
        std::fs::write(engine.root.path.join(format!("extra-{index}")), []).unwrap();
    }
    assert!(matches!(engine.recover(), Err(Error::DirectoryLimit)));
}

#[test]
fn published_delete_rechecks_marker_and_identity_after_a_crash() {
    let (_dir, engine) = fixture();
    provision(&engine);
    engine.cut.set(Some(2)); // The delete intent is durable, the file is intact.
    assert!(engine.delete(req(2, 1)).is_err());
    let disk = path(&engine);
    let original = disk.with_file_name("original");
    std::fs::rename(&disk, &original).unwrap();
    symlink(&original, &disk).unwrap();
    let restored = LocalVolumes::open(&engine.root.path, LIMITS).unwrap();
    assert_eq!(
        restored.delete(req(2, 1)).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(
        known(&restored).unwrap().state,
        VolumeState::OwnershipMismatch
    );
    assert!(disk.symlink_metadata().unwrap().is_symlink());
    assert!(original.is_file());
}

#[test]
fn durable_provision_binding_reports_a_missing_file() {
    let (_dir, engine) = fixture();
    engine.cut.set(Some(6)); // The binding is durable, sizing has not begun.
    assert!(engine.provision(req(1, 1), BLOCK).is_err());
    std::fs::remove_file(path(&engine)).unwrap();
    let restored = LocalVolumes::open(&engine.root.path, LIMITS).unwrap();
    assert_eq!(known(&restored).unwrap().state, VolumeState::Missing);
    assert_eq!(
        restored.provision(req(1, 1), BLOCK).unwrap(),
        Outcome::Refused(Refusal::Missing)
    );
    assert_eq!(
        restored.provision(req(2, 1), BLOCK).unwrap(),
        Outcome::Refused(Refusal::Existing)
    );
}

#[test]
fn transaction_contention_refuses_without_changing_the_journal() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let lock = engine.root.lock().unwrap();
    assert!(matches!(engine.delete(req(2, 1)), Err(Error::Busy)));
    drop(lock);
    assert_eq!(known(&engine).unwrap().state, VolumeState::Ready);
}

#[test]
#[cfg(target_os = "macos")]
fn darwin_acl_cannot_override_private_mode() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let status = Command::new("/bin/chmod")
        .args(["+a", "everyone allow write"])
        .arg(path(&engine))
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        known(&engine).unwrap().state,
        VolumeState::OwnershipMismatch
    );
    let status = Command::new("/bin/chmod")
        .args(["+a", "everyone allow add_file,delete_child"])
        .arg(&engine.root.path)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        std::fs::metadata(&engine.root.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(matches!(engine.recover(), Err(Error::PrivateRoot)));
}

#[test]
fn detach_requires_the_original_capability() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut holder = attach(&engine);
    assert_eq!(holder.identity(), id(1));
    assert_eq!(
        engine.detach(req(3, 1), None).unwrap(),
        Outcome::Refused(Refusal::AttachmentRequired)
    );
    assert_eq!(known(&engine).unwrap().state, VolumeState::AttachedLive);
    assert_eq!(
        engine.detach(req(4, 1), Some(&mut holder)).unwrap(),
        Outcome::Detached
    );
}

#[test]
fn delete_requires_the_owner_marker() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let disk = path(&engine);
    rustix::fs::fremovexattr(File::open(&disk).unwrap(), crate::disk::MARKER).unwrap();
    assert_eq!(
        engine.delete(req(2, 1)).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert!(disk.is_file());
}
