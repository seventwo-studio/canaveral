use super::*;
use crate::disk::{
    FsEvent, Hook, JOURNAL, LOCK, MARKER, RESERVE, ROOT_MARKER, STAGE_MARKER, STAGE_PREFIX,
};
use std::os::unix::fs::{symlink, FileExt, MetadataExt, PermissionsExt};

const LIMITS: Limits = Limits {
    max_volumes: 8,
    max_receipts: 64,
    max_logical_bytes: 64 * 1024 * 1024,
};
const NO: &Floors = &Floors::unplaced();
const SEALED: Exposure = Exposure::Descriptor(Confinement::OtherUser);

fn sequence(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

/// Provision uses epoch 1; the first attachment uses epoch 2.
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

/// The floor the engine issues for volume 1, copy 2.
fn fl(generation: u64, epoch: u64, deleted: bool) -> CopyFloor {
    CopyFloor {
        volume: id(1).volume,
        copy: id(1).copy,
        generation: sequence(generation),
        epoch: sequence(epoch),
        deleted,
    }
}

fn floor(generation: u64, epoch: u64) -> Floors {
    Floors::committed([fl(generation, epoch, false)], [])
}

fn attached(epoch: u64) -> Outcome {
    Outcome::Attached(fl(1, epoch, false))
}

fn detached(epoch: u64) -> Outcome {
    Outcome::Detached(fl(1, epoch, false))
}

fn resolved(epoch: u64) -> Outcome {
    Outcome::Resolved(fl(1, epoch, false))
}

fn deleted(epoch: u64) -> Outcome {
    Outcome::Deleted(fl(1, epoch, true))
}

/// The floor carried by a successful outcome.
fn issued(outcome: &Outcome) -> CopyFloor {
    match outcome {
        Outcome::Provisioned(_, floor)
        | Outcome::Attached(floor)
        | Outcome::Detached(floor)
        | Outcome::Grown(_, floor)
        | Outcome::Deleted(floor)
        | Outcome::Resolved(floor) => *floor,
        other => panic!("no floor in {other:?}"),
    }
}

/// A private root in the internal temporary directory, owned by one test.
fn private_root() -> (tempfile::TempDir, PathBuf) {
    // Linux's default /tmp is world-writable. Use a trusted ancestor.
    #[cfg(target_os = "linux")]
    let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    #[cfg(target_os = "macos")]
    let dir = tempfile::tempdir().unwrap();
    // tempfile follows the platform's TMPDIR spelling. The engine requires
    // the caller to supply its canonical absolute spelling on macOS.
    let path = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    (dir, path)
}

fn fixture_with(limits: Limits) -> (tempfile::TempDir, LocalVolumes) {
    let (dir, path) = private_root();
    let engine = LocalVolumes::open(&path, limits, NO).unwrap();
    (dir, engine)
}

fn fixture() -> (tempfile::TempDir, LocalVolumes) {
    fixture_with(LIMITS)
}

fn reopen(engine: &LocalVolumes) -> Result<LocalVolumes, Error> {
    LocalVolumes::open(&engine.root.path, LIMITS, NO)
}

fn path(engine: &LocalVolumes) -> PathBuf {
    engine.root.path.join(id(1).name())
}

fn provision(engine: &LocalVolumes) -> Outcome {
    let outcome = engine.provision(req(1, 1), 8 * BLOCK, NO).unwrap();
    assert!(matches!(outcome, Outcome::Provisioned(..)));
    assert_eq!(issued(&outcome), fl(1, 1, false));
    outcome
}

fn attach_as(engine: &LocalVolumes, request: Request, exposure: Exposure) -> Attachment {
    let result = engine.attach(request, exposure, NO).unwrap();
    assert_eq!(result.outcome, attached(request.identity.epoch.get()));
    result.attachment.unwrap()
}

/// The first attachment after `provision`, at epoch 2.
fn attach(engine: &LocalVolumes) -> Attachment {
    attach_as(engine, req(2, 2), SEALED)
}

fn refused_attach(engine: &LocalVolumes, request: Request) -> Outcome {
    engine.attach(request, SEALED, NO).unwrap().outcome
}

fn detach(engine: &LocalVolumes, request: Request, handle: &mut Attachment) -> Outcome {
    engine.detach(request, Some(handle), None, NO).unwrap()
}

fn known(engine: &LocalVolumes) -> Option<Observation> {
    engine
        .recover(NO)
        .unwrap()
        .into_iter()
        .find(|value| value.identity.is_some())
}

fn state(engine: &LocalVolumes) -> VolumeState {
    known(engine).unwrap().state
}

fn entry(engine: &LocalVolumes) -> Entry {
    let lock = engine.root.lock().unwrap();
    engine.read_recovered(&lock, NO).unwrap().entries[0]
}

fn events(engine: &LocalVolumes) -> Vec<FsEvent> {
    std::mem::take(&mut *engine.root.events.borrow_mut())
}

fn names(engine: &LocalVolumes) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&engine.root.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn attribute(path: &Path, name: &str) -> Vec<u8> {
    let file = File::open(path).unwrap();
    let mut value = vec![0; 4096];
    let length = rustix::fs::fgetxattr(&file, name, &mut value[..]).unwrap();
    value.truncate(length);
    value
}

fn set_attribute(path: &Path, name: &str, value: &[u8]) {
    let file = File::open(path).unwrap();
    rustix::fs::fsetxattr(&file, name, value, rustix::fs::XattrFlags::empty()).unwrap();
}

#[test]
fn operation_replay_and_compaction_are_durable() {
    let (_dir, engine) = fixture();
    let initial = provision(&engine);
    assert_eq!(engine.provision(req(1, 1), 8 * BLOCK, NO).unwrap(), initial);
    assert_eq!(
        engine.provision(req(1, 1), 16 * BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
    let mut handle = attach(&engine);
    let replay = engine.attach(req(2, 2), SEALED, NO).unwrap();
    assert_eq!(replay.outcome, attached(2));
    assert!(replay.attachment.is_none());
    assert_eq!(
        engine
            .attach(req(2, 2), Exposure::Path, NO)
            .unwrap()
            .outcome,
        Outcome::Refused(Refusal::OperationConflict)
    );
    assert_eq!(
        engine
            .attach(req(2, 2), Exposure::Descriptor(Confinement::Sandbox), NO)
            .unwrap()
            .outcome,
        Outcome::Refused(Refusal::OperationConflict)
    );
    assert_eq!(
        refused_attach(&engine, req(2, 3)),
        Outcome::Refused(Refusal::OperationConflict)
    );
    assert_eq!(detach(&engine, req(3, 2), &mut handle), detached(2));
    assert!(handle.disk().is_none());
    assert_eq!(
        engine.detach(req(3, 2), None, None, NO).unwrap(),
        detached(2)
    );
    assert_eq!(
        engine.detach(req(3, 2), None, Some(proof(2)), NO).unwrap(),
        Outcome::Refused(Refusal::OperationConflict)
    );
    let grown = engine.grow(req(4, 2), 16 * BLOCK, NO).unwrap();
    assert!(matches!(grown, Outcome::Grown(..)));
    assert_eq!(issued(&grown), fl(1, 2, false));
    assert_eq!(engine.grow(req(4, 2), 16 * BLOCK, NO).unwrap(), grown);
    let observed = engine.observe(req(5, 2), NO).unwrap();
    assert!(matches!(
        observed,
        Outcome::Observed(Observation {
            state: VolumeState::Ready,
            ..
        })
    ));
    assert_eq!(engine.delete(req(6, 2), NO).unwrap(), deleted(2));
    assert_eq!(engine.delete(req(6, 2), NO).unwrap(), deleted(2));
    assert!(matches!(
        engine.observe(req(5, 2), NO).unwrap(),
        Outcome::Observed(Observation {
            state: VolumeState::Deleted,
            ..
        })
    ));
    assert_eq!(
        engine.compact(req(7, 2), sequence(5), NO).unwrap(),
        Outcome::Compacted
    );
    let restored = reopen(&engine).unwrap();
    assert_eq!(
        restored.compact(req(7, 2), sequence(5), NO).unwrap(),
        Outcome::Compacted
    );
    assert_eq!(
        restored.compact(req(8, 2), sequence(8), NO).unwrap(),
        Outcome::Refused(Refusal::InvalidCompaction)
    );
    assert_eq!(
        restored.provision(req(1, 1), 8 * BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::OperationRetired)
    );
    assert_eq!(
        restored.provision(req(9, 2), 8 * BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::Stale)
    );
    assert!(!path(&restored).exists());
}

#[test]
fn crash_at_each_publication_boundary() {
    use Boundary::{Created, Effect, JournalDurable, JournalPinned, JournalRenamed, JournalStaged};
    let journal = [JournalStaged, JournalPinned, JournalRenamed, JournalDurable];
    // Every action runs as operation 3 at epoch 2, after provision at epoch 1.
    for (action, held) in [
        (Action::Provision(8 * BLOCK), None),
        (Action::Attach(SEALED), None),
        (Action::Detach(None), Some(SEALED)),
        (Action::Detach(Some(proof(2))), Some(Exposure::Path)),
        (Action::Resolve(proof(2)), Some(Exposure::Path)),
        (Action::Grow(16 * BLOCK), None),
        (Action::Delete, None),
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
            let mut handle = held.map(|exposure| attach_as(&engine, req(2, 2), exposure));
            if matches!(action, Action::Resolve(_)) {
                // The holder's handle is gone; only the stop proof remains.
                handle = None;
            }
            engine.trace.borrow_mut().clear();
            if position < expected.len() {
                engine.cut.set(Some(position));
            }
            let result = engine.run(req(3, 2), action, handle.as_mut(), NO);
            let error = result.as_ref().err().map(ToString::to_string);
            assert_eq!(
                result.is_err(),
                position < expected.len(),
                "{action:?} at {position}: {error:?}"
            );
            assert_eq!(
                &*engine.trace.borrow(),
                &expected[..(position + 1).min(expected.len())],
                "{action:?} at {position}: {error:?}"
            );
            drop(result);
            drop(handle);
            let restored = reopen(&engine).unwrap();
            if (matches!(
                action,
                Action::Attach(_) | Action::Detach(_) | Action::Resolve(_)
            ) && (1..6).contains(&position))
                || (matches!(action, Action::Provision(_)) && (1..4).contains(&position))
            {
                let replay = restored.run(req(3, 2), action, None, NO).unwrap();
                assert_eq!(replay.outcome, Outcome::Refused(Refusal::Interrupted));
                assert!(replay.attachment.is_none());
            }
            let state = known(&restored).map(|observation| observation.state);
            let left = names(&restored);
            assert!(
                !left.iter().any(|name| name.starts_with(STAGE_PREFIX)),
                "{action:?} at {position}: {left:?}"
            );
            match action {
                // Before the marked file has its final name, recovery has
                // nothing to adopt. After that, the intent nonce proves it.
                Action::Provision(_) if position < 4 => {
                    assert_eq!(state, None, "{position}");
                    let unowned = restored.recover(NO).unwrap().iter().any(|entry| {
                        entry.state == VolumeState::Unowned
                            && entry.unowned_name.as_deref() == Some(id(1).name().as_bytes())
                    });
                    assert!(!unowned, "{position}");
                }
                Action::Provision(size) => {
                    assert_eq!(state, Some(VolumeState::Ready));
                    assert!(matches!(
                        restored.provision(req(3, 2), size, NO).unwrap(),
                        Outcome::Provisioned(usage, _) if usage.logical == size
                    ));
                }
                Action::Attach(_) if position == 0 => assert_eq!(state, Some(VolumeState::Ready)),
                Action::Attach(_) => assert_eq!(state, Some(VolumeState::AttachedUncertain)),
                Action::Detach(_) | Action::Resolve(_) if position < 6 => assert_eq!(
                    state,
                    Some(VolumeState::AttachedUncertain),
                    "{action:?} at {position}"
                ),
                Action::Detach(_) | Action::Resolve(_) => {
                    assert_eq!(state, Some(VolumeState::Ready), "{action:?}");
                    let recorded = entry(&restored).last_resolution;
                    assert_eq!(recorded, action.proof(), "{action:?}");
                }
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

impl Action {
    fn proof(self) -> Option<StopAttestation> {
        match self {
            Action::Detach(proof) => proof,
            Action::Resolve(proof) => Some(proof),
            _ => None,
        }
    }
}

#[test]
fn every_operation_flushes_before_its_effect() {
    use FsEvent::*;
    let publish = [
        JournalSync,
        StageDirectorySync,
        WatermarkSync,
        JournalRename,
        JournalDirectorySync,
    ];
    let expect = |steps: &[&[FsEvent]]| -> Vec<FsEvent> {
        let mut all = vec![RecoverySync];
        for step in steps {
            all.extend_from_slice(step);
        }
        all
    };
    let (_dir, engine) = fixture();
    events(&engine);
    provision(&engine);
    assert_eq!(
        events(&engine),
        expect(&[
            &publish,
            &[VolumeCreate, DataSync, DataDirectorySync],
            &publish,
            &[Size, DataSync],
            &publish,
        ]),
        "provision"
    );
    let mut handle = attach(&engine);
    assert_eq!(
        events(&engine),
        expect(&[&publish, &[Hold, DataSync], &publish, &[Export]]),
        "attach"
    );
    assert_eq!(detach(&engine, req(3, 2), &mut handle), detached(2));
    assert_eq!(
        events(&engine),
        expect(&[&publish, &[DataSync, Release, DataSync], &publish]),
        "detach"
    );
    engine.grow(req(4, 2), 16 * BLOCK, NO).unwrap();
    assert_eq!(
        events(&engine),
        expect(&[&publish, &[Size, DataSync], &publish]),
        "grow"
    );
    drop(attach_as(&engine, req(5, 3), Exposure::Path));
    events(&engine);
    assert_eq!(
        engine.resolve_detach(req(6, 3), proof(3), NO).unwrap(),
        resolved(3)
    );
    assert_eq!(
        events(&engine),
        expect(&[&publish, &[Release, DataSync], &publish]),
        "resolve"
    );
    engine.observe(req(7, 3), NO).unwrap();
    assert!(events(&engine).is_empty(), "observe");
    assert_eq!(engine.delete(req(8, 3), NO).unwrap(), deleted(3));
    assert_eq!(
        events(&engine),
        expect(&[&publish, &[Unlink, DataDirectorySync], &publish]),
        "delete"
    );
}

#[test]
fn disk_full_allows_detach_and_delete_and_restores_headroom() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut handle = attach(&engine);
    let reserve = engine.root.path.join(RESERVE);
    let metadata = reserve.metadata().unwrap();
    assert!(metadata.len() > LIMITS.journal_bytes() as u64);
    assert!(metadata.blocks() * 512 >= metadata.len());

    // Fail the checkpoint write and the attempt to replenish the reserve.
    engine
        .root
        .faults
        .borrow_mut()
        .extend([Hook::JournalWrite, Hook::ReserveAllocate]);
    assert_eq!(detach(&engine, req(3, 2), &mut handle), detached(2));
    assert!(!reserve.exists());
    assert!(engine.root.faults.borrow().is_empty());
    assert!(matches!(
        engine.observe(req(3, 2), NO).unwrap(),
        Outcome::Observed(_)
    ));
    assert!(!reserve.exists());
    let restored = reopen(&engine).unwrap();
    assert_eq!(
        restored.detach(req(3, 2), None, None, NO).unwrap(),
        detached(2)
    );
    assert!(reserve.exists());

    restored.root.faults.borrow_mut().push(Hook::JournalWrite);
    let freed = reserve.clone();
    restored.root.hooks.borrow_mut().push((
        Hook::ReserveAllocate,
        Box::new(move || assert!(!freed.exists())),
    ));
    assert_eq!(restored.delete(req(4, 2), NO).unwrap(), deleted(2));
    assert!(reserve.metadata().unwrap().blocks() * 512 > LIMITS.journal_bytes() as u64);
    assert!(!path(&restored).exists());
    assert_eq!(
        reopen(&restored).unwrap().delete(req(4, 2), NO).unwrap(),
        deleted(2)
    );
}

#[test]
fn detach_writeback_errors_leave_the_copy_held() {
    for fault in [Hook::Sync(FsEvent::DataSync), Hook::MarkerSync] {
        let (_dir, engine) = fixture();
        provision(&engine);
        let mut handle = attach(&engine);
        let reserve = engine.root.path.join(RESERVE);
        let inode = reserve.metadata().unwrap().ino();
        engine.root.faults.borrow_mut().push(fault);

        let error = engine
            .detach(req(3, 2), Some(&mut handle), None, NO)
            .unwrap_err();
        assert!(no_space(&error), "{fault:?}: {error}");
        assert!(handle.disk().is_none());
        assert_eq!(reserve.metadata().unwrap().ino(), inode);
        let restored = reopen(&engine).unwrap();
        assert_eq!(state(&restored), VolumeState::AttachedUncertain);
        assert_eq!(
            restored.detach(req(3, 2), None, None, NO).unwrap(),
            Outcome::Refused(Refusal::Interrupted)
        );
        assert_eq!(
            refused_attach(&restored, req(4, 3)),
            Outcome::Refused(Refusal::NotDetached)
        );
    }
}

#[test]
fn checkpoint_flush_errors_abort_publication_before_effect() {
    use FsEvent::*;
    for event in [
        JournalSync,
        StageDirectorySync,
        WatermarkSync,
        JournalDirectorySync,
    ] {
        let (_dir, engine) = fixture();
        provision(&engine);
        let reserve = engine.root.path.join(RESERVE);
        let inode = reserve.metadata().unwrap().ino();
        events(&engine);
        engine.root.faults.borrow_mut().push(Hook::Sync(event));

        let error = engine.delete(req(2, 1), NO).unwrap_err();
        assert!(no_space(&error), "{event:?}: {error}");
        assert!(path(&engine).exists());
        assert_eq!(reserve.metadata().unwrap().ino(), inode);
        let failed_trace = events(&engine);
        assert!(!failed_trace.contains(&event) && !failed_trace.contains(&Unlink));

        if matches!(event, WatermarkSync | JournalDirectorySync) {
            assert!(matches!(engine.observe(req(2, 1), NO), Err(Error::Busy)));
        }
        assert_eq!(engine.delete(req(2, 1), NO).unwrap(), deleted(1));
        let recovered_trace = events(&engine);
        let unlink = recovered_trace
            .iter()
            .position(|event| *event == Unlink)
            .unwrap();
        assert!(recovered_trace[..unlink].contains(&JournalDirectorySync));
    }
}

#[test]
fn observe_leaves_pending_journal_for_recovery() {
    for boundary in [1, 3] {
        let (_dir, engine) = fixture();
        provision(&engine);
        engine.cut.set(Some(boundary));
        assert!(engine.attach(req(2, 2), SEALED, NO).is_err());
        let journal = engine.root.path.join(JOURNAL);
        let before = std::fs::read(&journal).unwrap();
        let names_before = names(&engine);
        events(&engine);
        assert!(matches!(engine.observe(req(2, 2), NO), Err(Error::Busy)));
        assert_eq!(std::fs::read(&journal).unwrap(), before);
        assert_eq!(names(&engine), names_before);
        assert!(events(&engine).is_empty());
        assert_eq!(state(&engine), VolumeState::AttachedUncertain);
    }
}

#[test]
fn writer_handoff_preserves_data_and_requires_stop_proof() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut holder = attach(&engine);
    assert!(holder.path().is_none());
    let duplicate = File::from(holder.disk().unwrap().try_clone_to_owned().unwrap());
    duplicate.write_at(b"volume bytes", BLOCK).unwrap();
    assert_eq!(
        refused_attach(&engine, req(3, 3)),
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        engine.delete(req(4, 2), NO).unwrap(),
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        engine.grow(req(5, 2), 16 * BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        detach(&engine, req(6, 2), &mut holder),
        Outcome::Refused(Refusal::Busy)
    );
    assert_eq!(state(&engine), VolumeState::AttachedLive);
    drop(duplicate);
    assert_eq!(state(&engine), VolumeState::AttachedUncertain);
    assert_eq!(
        refused_attach(&engine, req(7, 3)),
        Outcome::Refused(Refusal::NotDetached)
    );
    assert_eq!(
        engine.resolve_detach(req(8, 2), proof(3), NO).unwrap(),
        Outcome::Refused(Refusal::InvalidProof)
    );
    assert_eq!(
        engine.resolve_detach(req(9, 2), proof(2), NO).unwrap(),
        resolved(2)
    );
    assert_eq!(
        engine.resolve_detach(req(9, 2), proof(2), NO).unwrap(),
        resolved(2)
    );
    assert_eq!(
        refused_attach(&engine, req(10, 2)),
        Outcome::Refused(Refusal::Stale)
    );
    let mut next = attach_as(&engine, req(11, 3), SEALED);
    let before = std::fs::read(path(&engine)).unwrap();
    assert_eq!(
        &before[BLOCK as usize..BLOCK as usize + 12],
        b"volume bytes"
    );
    assert_eq!(detach(&engine, req(12, 3), &mut next), detached(3));
    assert_eq!(std::fs::read(path(&engine)).unwrap(), before);
    drop(attach_as(&engine, req(13, 4), SEALED));
    assert_eq!(
        engine.compact(req(14, 4), sequence(9), NO).unwrap(),
        Outcome::Compacted
    );
    // Only the latest attestation stays on the entry, by design.
    assert_eq!(
        entry(&reopen(&engine).unwrap()).last_resolution,
        Some(proof(2))
    );
}

#[test]
fn path_exposure_detach_requires_a_stop_proof() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut holder = attach_as(&engine, req(2, 2), Exposure::Path);
    let exported = holder.path().unwrap().to_path_buf();
    assert_eq!(exported, path(&engine));
    // The consumer opens the exported path: a writer the lock cannot see.
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(&exported)
        .unwrap();
    assert_eq!(
        detach(&engine, req(3, 2), &mut holder),
        Outcome::Refused(Refusal::InvalidProof)
    );
    assert_eq!(
        engine
            .detach(req(4, 2), Some(&mut holder), Some(proof(3)), NO)
            .unwrap(),
        Outcome::Refused(Refusal::InvalidProof)
    );
    assert!(holder.disk().is_some());
    assert_eq!(
        refused_attach(&engine, req(5, 3)),
        Outcome::Refused(Refusal::NotDetached)
    );
    writer.write_at(b"late", 0).unwrap();
    drop(writer);
    assert_eq!(
        engine
            .detach(req(6, 2), Some(&mut holder), Some(proof(2)), NO)
            .unwrap(),
        detached(2)
    );
    assert!(holder.path().is_none());
    assert_eq!(state(&engine), VolumeState::Ready);
    assert_eq!(entry(&engine).last_resolution, Some(proof(2)));
    // A confined descriptor attachment never exposes the path and keeps the
    // lock-proven detach. An optional proof is checked and recorded.
    let mut sealed = attach_as(&engine, req(7, 3), SEALED);
    assert!(sealed.path().is_none());
    assert_eq!(
        engine
            .detach(req(8, 3), Some(&mut sealed), Some(proof(2)), NO)
            .unwrap(),
        Outcome::Refused(Refusal::InvalidProof)
    );
    assert_eq!(detach(&engine, req(9, 3), &mut sealed), detached(3));
}

#[test]
fn attach_must_raise_the_epoch() {
    let (_dir, engine) = fixture();
    provision(&engine);
    // Reusing the provision epoch would leave the committed floor unchanged.
    for (operation, exposure) in [(2, SEALED), (3, Exposure::Path)] {
        assert_eq!(
            engine
                .attach(req(operation, 1), exposure, NO)
                .unwrap()
                .outcome,
            Outcome::Refused(Refusal::Stale)
        );
    }
    let mut holder = attach_as(&engine, req(4, 2), SEALED);
    assert_eq!(detach(&engine, req(5, 2), &mut holder), detached(2));
    assert_eq!(
        refused_attach(&engine, req(6, 2)),
        Outcome::Refused(Refusal::Stale)
    );
    assert_eq!(
        engine.attach(req(7, 3), SEALED, NO).unwrap().outcome,
        attached(3)
    );
}

#[test]
fn outcomes_issue_the_floor_to_commit() {
    // A caller that commits only issued floors can always reopen the root,
    // whatever epochs its requests carried.
    let (_dir, engine) = fixture();
    let opens = |floors: &[CopyFloor]| {
        LocalVolumes::open(
            &engine.root.path,
            LIMITS,
            &Floors::committed(floors.iter().copied(), []),
        )
        .map(drop)
    };
    let mut committed = vec![issued(&provision(&engine))];
    // A grow at a request epoch above the copy's own leaves its floor.
    let grown = engine.grow(req(2, 5), 16 * BLOCK, NO).unwrap();
    assert_eq!(issued(&grown), fl(1, 1, false));
    committed.push(issued(&grown));
    assert!(opens(&committed).is_ok());
    // Trap: committing the request epoch would refuse the whole root.
    assert!(matches!(
        opens(&[fl(1, 5, false)]),
        Err(Error::JournalBehind)
    ));
    let reply = engine.attach(req(6, 2), SEALED, NO).unwrap();
    assert_eq!(issued(&reply.outcome), fl(1, 2, false));
    committed.push(issued(&reply.outcome));
    let mut holder = reply.attachment.unwrap();
    // A refused attach issues no floor. Committing its epoch is the trap.
    let refused = refused_attach(&engine, req(3, 4));
    assert_eq!(refused, Outcome::Refused(Refusal::NotDetached));
    assert!(matches!(
        opens(&[fl(1, 4, false)]),
        Err(Error::JournalBehind)
    ));
    assert!(opens(&committed).is_ok());
    let outcome = detach(&engine, req(4, 2), &mut holder);
    assert_eq!(outcome, detached(2));
    // A replay issues the same floor.
    assert_eq!(engine.detach(req(4, 2), None, None, NO).unwrap(), outcome);
    committed.push(issued(&outcome));
    let removed = engine.delete(req(5, 2), NO).unwrap();
    assert_eq!(removed, deleted(2));
    committed.push(issued(&removed));
    assert!(opens(&committed).is_ok());
}
#[test]
fn older_checkpoint_is_refused() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let journal = engine.root.path.join(JOURNAL);
    let saved = std::fs::read(&journal).unwrap();
    drop(attach(&engine));
    assert_eq!(state(&engine), VolumeState::AttachedUncertain);
    std::fs::write(&journal, &saved).unwrap();
    assert!(matches!(reopen(&engine), Err(Error::JournalBehind)));
    assert!(matches!(engine.recover(NO), Err(Error::JournalBehind)));
    assert!(matches!(
        engine.delete(req(3, 1), NO),
        Err(Error::JournalBehind)
    ));
    assert_eq!(std::fs::read(&journal).unwrap(), saved);
    assert!(path(&engine).is_file());
}

#[test]
fn volume_marker_holds_when_journal_and_watermark_roll_back() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let journal = engine.root.path.join(JOURNAL);
    let saved = std::fs::read(&journal).unwrap();
    let watermark = attribute(&engine.root.path, ROOT_MARKER);
    drop(attach(&engine));
    std::fs::write(&journal, &saved).unwrap();
    set_attribute(&engine.root.path, ROOT_MARKER, &watermark);
    let restored = reopen(&engine).unwrap();
    assert_eq!(state(&restored), VolumeState::JournalBehind);
    assert_eq!(
        refused_attach(&restored, req(3, 2)),
        Outcome::Refused(Refusal::JournalBehind)
    );
    assert_eq!(
        restored.delete(req(4, 1), NO).unwrap(),
        Outcome::Refused(Refusal::JournalBehind)
    );
    assert_eq!(
        restored.grow(req(5, 1), 16 * BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::JournalBehind)
    );
    assert!(path(&restored).is_file());
}

#[test]
fn missing_journal_on_an_initialised_root_refuses() {
    let (_dir, engine) = fixture();
    provision(&engine);
    assert_eq!(engine.delete(req(2, 1), NO).unwrap(), deleted(1));
    std::fs::remove_file(engine.root.path.join(JOURNAL)).unwrap();
    assert!(matches!(reopen(&engine), Err(Error::JournalBehind)));
    assert!(matches!(
        engine.provision(req(1, 1), 8 * BLOCK, NO),
        Err(Error::JournalBehind)
    ));
    assert!(!engine.root.path.join(JOURNAL).exists());
    assert!(!path(&engine).exists());
}

#[test]
fn removed_journal_and_watermark_do_not_start_the_root_empty() {
    // Without floors, a root that lost both its journal and its watermark
    // still holds volume records, so it is not a new root.
    let (_dir, engine) = fixture();
    provision(&engine);
    drop(attach(&engine));
    std::fs::remove_file(engine.root.path.join(JOURNAL)).unwrap();
    rustix::fs::fremovexattr(File::open(&engine.root.path).unwrap(), ROOT_MARKER).unwrap();
    assert!(matches!(reopen(&engine), Err(Error::JournalBehind)));
    assert!(matches!(engine.recover(NO), Err(Error::JournalBehind)));
    assert!(!engine.root.path.join(JOURNAL).exists());
    assert!(path(&engine).is_file());
    // An unowned file without a record does not block a new root.
    let (_other, fresh) = private_root();
    std::fs::write(fresh.join(id(1).name()), b"unowned").unwrap();
    assert!(LocalVolumes::open(&fresh, LIMITS, NO).is_ok());
}

#[test]
fn committed_floors_refuse_a_consistent_restore() {
    let (_dir, engine) = fixture();
    let provisioned = issued(&provision(&engine));
    // A whole-root restore: journal, watermark and marker all from before.
    let journal = engine.root.path.join(JOURNAL);
    let saved = std::fs::read(&journal).unwrap();
    let watermark = attribute(&engine.root.path, ROOT_MARKER);
    let marker = attribute(&path(&engine), MARKER);
    // An attach that reuses the provision epoch would leave the floor where
    // the restore lands, and let a second writer in.
    assert_eq!(
        refused_attach(&engine, req(2, 1)),
        Outcome::Refused(Refusal::Stale)
    );
    let reply = engine.attach(req(3, 2), SEALED, NO).unwrap();
    let mut handle = reply.attachment.unwrap();
    let issued_floor = issued(&reply.outcome);
    assert_eq!(issued_floor, fl(1, 2, false));
    assert!(issued_floor.epoch() > provisioned.epoch());
    let outcome = detach(&engine, req(4, 2), &mut handle);
    let committed = Floors::committed([provisioned, issued_floor, issued(&outcome)], []);
    assert!(LocalVolumes::open(&engine.root.path, LIMITS, &committed).is_ok());
    std::fs::write(&journal, &saved).unwrap();
    set_attribute(&engine.root.path, ROOT_MARKER, &watermark);
    set_attribute(&path(&engine), MARKER, &marker);
    // Locally the restore is consistent and cannot be detected.
    assert_eq!(state(&reopen(&engine).unwrap()), VolumeState::Ready);
    assert!(matches!(
        LocalVolumes::open(&engine.root.path, LIMITS, &committed),
        Err(Error::JournalBehind)
    ));
    // Floors passed on one call hold for every later call.
    assert!(matches!(
        engine.observe(req(5, 1), &committed),
        Err(Error::JournalBehind)
    ));
    assert!(matches!(engine.recover(NO), Err(Error::JournalBehind)));

    // A committed volume delete, a copy the root lost and requests below a
    // floor are refused as well.
    let deleted = Floors::committed([], [id(1).volume]);
    let (_fresh, root) = private_root();
    let other = LocalVolumes::open(&root, LIMITS, NO).unwrap();
    assert_eq!(
        other.provision(req(1, 1), 8 * BLOCK, &deleted).unwrap(),
        Outcome::Refused(Refusal::Stale)
    );
    assert!(matches!(
        LocalVolumes::open(&root, LIMITS, &committed),
        Err(Error::JournalBehind)
    ));
    let current = LocalVolumes::open(&root, LIMITS, NO).unwrap();
    assert!(matches!(
        current.provision(req(2, 1), 8 * BLOCK, NO).unwrap(),
        Outcome::Provisioned(..)
    ));
    drop(attach_as(&current, req(3, 3), SEALED));
    assert_eq!(
        current
            .resolve_detach(req(4, 2), proof(2), &floor(1, 3))
            .unwrap(),
        Outcome::Refused(Refusal::Stale)
    );
    assert!(matches!(
        current.delete(req(5, 3), &deleted),
        Err(Error::JournalBehind)
    ));
}

#[test]
fn confinement_is_recorded_and_never_exposes_the_path() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut epoch = 1;
    for exposure in [
        Exposure::Descriptor(Confinement::OtherUser),
        Exposure::Descriptor(Confinement::Sandbox),
        Exposure::Path,
    ] {
        epoch += 1;
        let mut holder = attach_as(&engine, req(epoch * 10, epoch), exposure);
        assert_eq!(holder.path().is_some(), exposure == Exposure::Path);
        assert_eq!(entry(&engine).attached, Some(exposure));
        let marker: serde_json::Value =
            serde_json::from_slice(&attribute(&path(&engine), MARKER)).unwrap();
        assert_eq!(
            marker["state"]["attached"],
            serde_json::to_value(Some(exposure)).unwrap()
        );
        let stop = (exposure == Exposure::Path).then(|| proof(epoch));
        assert_eq!(
            engine
                .detach(req(epoch * 10 + 1, epoch), Some(&mut holder), stop, NO)
                .unwrap(),
            detached(epoch)
        );
    }
}

#[test]
fn failed_staging_marker_removes_the_staging_file() {
    let (_dir, engine) = fixture();
    provision(&engine);
    // More failures than the directory may hold: each must clean up after
    // itself, or the root would fill with unowned staging files.
    let failures = LIMITS.directory_entries() + 2;
    for attempt in 0..failures {
        engine.root.faults.borrow_mut().push(Hook::StageMarker);
        assert!(
            engine.grow(req(2, 1), 16 * BLOCK, NO).is_err(),
            "attempt {attempt}"
        );
        assert!(engine.root.faults.borrow().is_empty());
        let left = names(&engine);
        assert!(
            !left.iter().any(|name| name.starts_with(STAGE_PREFIX)),
            "attempt {attempt}: {left:?}"
        );
    }
    // The name is swapped before the failure: cleanup leaves the substitute.
    let root = engine.root.path.clone();
    engine.root.hooks.borrow_mut().push((
        Hook::StageMarker,
        Box::new(move || {
            let staged = std::fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .find(|name| name.starts_with(STAGE_PREFIX))
                .unwrap();
            std::fs::rename(root.join(&staged), root.join("displaced-stage")).unwrap();
            std::fs::write(root.join(&staged), b"substitute").unwrap();
        }),
    ));
    engine.root.faults.borrow_mut().push(Hook::StageMarker);
    assert!(engine.grow(req(3, 1), 16 * BLOCK, NO).is_err());
    let left: Vec<String> = names(&engine)
        .into_iter()
        .filter(|name| name.starts_with(STAGE_PREFIX))
        .collect();
    assert_eq!(left.len(), 1);
    assert_eq!(
        std::fs::read(engine.root.path.join(&left[0])).unwrap(),
        b"substitute"
    );
    assert_eq!(state(&engine), VolumeState::Ready);
    assert!(matches!(
        engine.observe(req(2, 1), NO).unwrap(),
        Outcome::Observed(_)
    ));
}

#[test]
fn unsupported_filesystems_are_refused() {
    // Device filesystems are never local block storage on either platform.
    assert!(matches!(
        LocalVolumes::open(Path::new("/dev"), LIMITS, NO),
        Err(Error::UnsupportedFilesystem)
    ));
    #[cfg(target_os = "linux")]
    if Path::new("/dev/shm").is_dir() {
        // The tmpfs mount is also a group/other-writable ancestor.
        assert!(matches!(
            LocalVolumes::open(Path::new("/dev/shm"), LIMITS, NO),
            Err(Error::UnsupportedFilesystem)
        ));
    }
    // An operator can name a mount to check, such as one that ignores
    // ownership. Hosted runners have none.
    if let Some(root) = std::env::var_os("CANAVERAL_TEST_UNSUPPORTED_ROOT") {
        let dir = tempfile::tempdir_in(root).unwrap();
        let path = dir.path().canonicalize().unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            LocalVolumes::open(&path, LIMITS, NO),
            Err(Error::UnsupportedFilesystem)
        ));
    }
}

#[test]
fn filesystem_classifier_uses_recorded_values() {
    use crate::disk::{darwin_filesystem, linux_filesystem};
    // statfs f_type values from linux/magic.h and the filesystem sources.
    for (magic, local) in [
        (0xef53, true),       // ext4
        (0x5846_5342, true),  // xfs
        (0x9123_683e, true),  // btrfs
        (0x6969, false),      // nfs
        (0xfe53_4d42, false), // smb2
        (0xff53_4d42, false), // cifs
        (0x6573_5546, false), // fuse
        (0x0102_1997, false), // 9p
        (0x4d44, false),      // vfat
        (0x2011_bab0, false), // exfat
        (0x0102_1994, false), // tmpfs and devtmpfs
        (0x794c_7630, false), // overlayfs
        (0x00c3_6400, false), // ceph
    ] {
        assert_eq!(linux_filesystem(magic), local, "{magic:#x}");
    }
    // Darwin statfs mount flags.
    const LOCAL: u64 = 0x1000;
    const NOSUID: u64 = 0x8;
    const NODEV: u64 = 0x10;
    const JOURNALED: u64 = 0x0080_0000;
    const DONTBROWSE: u64 = 0x0010_0000;
    const IGNORE_OWNERSHIP: u64 = 0x0020_0000;
    for (name, flags, local) in [
        (&b"apfs"[..], LOCAL | JOURNALED | DONTBROWSE, true),
        (b"hfs", LOCAL | JOURNALED, true),
        // An external APFS volume mounted with ownership disabled.
        (
            b"apfs",
            LOCAL | NODEV | NOSUID | JOURNALED | IGNORE_OWNERSHIP,
            false,
        ),
        (b"apfs", JOURNALED, false),
        (b"smbfs", NODEV | NOSUID, false),
        (b"nfs", 0, false),
        (b"msdos", LOCAL | NODEV | NOSUID, false),
        (b"exfat", LOCAL | NODEV | NOSUID, false),
        (b"macfuse", LOCAL | NODEV | NOSUID, false),
        (b"devfs", LOCAL, false),
    ] {
        assert_eq!(
            darwin_filesystem(name, flags),
            local,
            "{} {flags:#x}",
            String::from_utf8_lossy(name)
        );
    }
}

#[test]
fn ownership_substitutions_are_refused() {
    for substitution in ["inode", "symlink", "mode", "hardlink", "marker", "nonce"] {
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
            "marker" => rustix::fs::fremovexattr(File::open(&path).unwrap(), MARKER).unwrap(),
            "nonce" => {
                // The same fencing state under another binding's nonce.
                let mut marker: serde_json::Value =
                    serde_json::from_slice(&attribute(&path, MARKER)).unwrap();
                marker["nonce"] = serde_json::json!(Uuid::from_u128(7));
                set_attribute(&path, MARKER, &serde_json::to_vec(&marker).unwrap());
            }
            _ => unreachable!(),
        }
        assert_eq!(
            state(&engine),
            VolumeState::OwnershipMismatch,
            "{substitution}"
        );
        assert_eq!(
            refused_attach(&engine, req(2, 2)),
            Outcome::Refused(Refusal::Ownership),
            "{substitution}"
        );
        assert_eq!(
            engine.delete(req(3, 1), NO).unwrap(),
            Outcome::Refused(Refusal::Ownership),
            "{substitution}"
        );
        assert!(path.symlink_metadata().is_ok(), "{substitution}");
    }
}

#[test]
fn volume_open_never_follows_a_swapped_symlink() {
    // The entry is a regular file when inspected and a symlink to the
    // genuine file when opened. Attach opens the file in its preflight and
    // again for the descriptor it hands out. For the second open only
    // O_NOFOLLOW refuses the swap.
    for skipped in 0..2 {
        let (_dir, engine) = fixture();
        provision(&engine);
        let disk = path(&engine);
        let displaced = disk.with_file_name("displaced");
        let (from, to) = (disk.clone(), displaced.clone());
        let mut hooks = engine.root.hooks.borrow_mut();
        for _ in 0..skipped {
            hooks.push((Hook::BeforeDataOpen, Box::new(|| {})));
        }
        hooks.push((
            Hook::BeforeDataOpen,
            Box::new(move || {
                std::fs::rename(&from, &to).unwrap();
                symlink(&to, &from).unwrap();
            }),
        ));
        drop(hooks);
        assert_eq!(
            refused_attach(&engine, req(2, 2)),
            Outcome::Refused(Refusal::Ownership),
            "swap before open {skipped}"
        );
        assert!(engine.root.hooks.borrow().is_empty());
        assert!(disk.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::metadata(&displaced).unwrap().len(), 8 * BLOCK);
    }
}

#[test]
fn unowned_and_missing_are_distinct_and_never_adopted() {
    let (_dir, engine) = fixture();
    let path = path(&engine);
    std::fs::write(&path, b"unowned").unwrap();
    let observed = engine.recover(NO).unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].state, VolumeState::Unowned);
    assert_eq!(
        engine.provision(req(1, 1), 8 * BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(
        engine.delete(req(2, 1), NO).unwrap(),
        Outcome::Refused(Refusal::Missing)
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"unowned");
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        engine.provision(req(3, 1), 8 * BLOCK, NO).unwrap(),
        Outcome::Provisioned(..)
    ));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(state(&engine), VolumeState::Missing);
    assert_eq!(
        engine.delete(req(4, 1), NO).unwrap(),
        Outcome::Refused(Refusal::Missing)
    );
}

#[test]
fn sparse_usage_tracks_physical_blocks_and_grow_preserves_bytes() {
    let (_dir, engine) = fixture();
    let Outcome::Provisioned(empty, _) = engine.provision(req(1, 1), 4 * 1024 * 1024, NO).unwrap()
    else {
        panic!("not provisioned")
    };
    assert!(empty.allocated <= BLOCK * 4, "{empty:?}");
    let mut holder = attach(&engine);
    let descriptor = File::from(holder.disk().unwrap().try_clone_to_owned().unwrap());
    let data: Vec<u8> = (0..BLOCK as usize * 64)
        .map(|index| (index % 251) as u8)
        .collect();
    descriptor.write_all_at(&data, BLOCK).unwrap();
    drop(descriptor);
    assert_eq!(detach(&engine, req(3, 2), &mut holder), detached(2));
    let used = known(&engine).unwrap().usage.unwrap();
    assert!(used.allocated > empty.allocated, "{used:?}");
    let Outcome::Grown(grown, _) = engine.grow(req(4, 2), empty.logical * 2, NO).unwrap() else {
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
        engine.grow(req(5, 2), empty.logical, NO).unwrap(),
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
    assert!(LocalVolumes::open(Path::new("."), LIMITS, NO).is_err());
    assert!(matches!(
        LocalVolumes::open(
            &engine.root.path,
            Limits {
                max_receipts: 0,
                ..LIMITS
            },
            NO
        ),
        Err(Error::InvalidLimits)
    ));
    assert_eq!(
        engine.provision(req(1, 1), BLOCK + 1, NO).unwrap(),
        Outcome::Refused(Refusal::InvalidSize)
    );
    assert_eq!(
        engine
            .provision(req(2, 1), LIMITS.max_logical_bytes + BLOCK, NO)
            .unwrap(),
        Outcome::Refused(Refusal::InvalidSize)
    );
    assert!(matches!(
        engine.provision(req(3, 1), BLOCK, NO).unwrap(),
        Outcome::Provisioned(..)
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
                BLOCK,
                NO
            )
            .unwrap(),
        Outcome::Refused(Refusal::Capacity)
    );
    assert_eq!(
        engine.provision(req(5, 1), BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::Existing)
    );
    assert!(matches!(
        engine.observe(req(5, 1), NO).unwrap(),
        Outcome::Observed(_)
    ));
    assert!(matches!(
        engine.grow(req(6, 1), 2 * BLOCK, NO),
        Err(Error::ReceiptLimit)
    ));
    assert_eq!(
        engine.compact(req(7, 1), sequence(4), NO).unwrap(),
        Outcome::Compacted
    );
    assert!(engine.observe(req(8, 1), NO).is_ok());
    let link = dir.path().join("root-alias");
    symlink(&engine.root.path, &link).unwrap();
    assert!(matches!(
        LocalVolumes::open(&engine.root.path.join("root-alias"), LIMITS, NO),
        Err(Error::PrivateRoot)
    ));
    std::fs::set_permissions(&engine.root.path, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert!(matches!(engine.recover(NO), Err(Error::PrivateRoot)));
}

#[test]
fn rejects_writable_ancestors_on_open_and_on_existing_engine() {
    let (_dir, parent) = private_root();
    let root = parent.join("intermediate").join("volume-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let engine = LocalVolumes::open(&root, LIMITS, NO).unwrap();
    for mode in [0o720, 0o702, 0o1777] {
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(matches!(
            LocalVolumes::open(&root, LIMITS, NO),
            Err(Error::PrivateRoot)
        ));
        assert!(matches!(
            engine.observe(req(1, 1), NO),
            Err(Error::PrivateRoot)
        ));
    }
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn corrupt_journal_is_never_reinitialized() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let path = engine.root.path.join(JOURNAL);
    let mut contents = std::fs::read(&path).unwrap();
    let last = contents.len() - 1;
    contents[last] ^= 1;
    std::fs::write(&path, &contents).unwrap();
    // It no longer matches the watermark, so it is not the committed record.
    assert!(matches!(reopen(&engine), Err(Error::JournalBehind)));
    assert_eq!(std::fs::read(&path).unwrap(), contents);
    // A journal without the root's watermark is never adopted either.
    let (_other, fresh) = fixture();
    rustix::fs::fremovexattr(File::open(&fresh.root.path).unwrap(), ROOT_MARKER).unwrap();
    assert!(matches!(reopen(&fresh), Err(Error::Journal)));
}

#[test]
fn directory_scan_is_bounded() {
    let (_dir, engine) = fixture();
    for index in 0..=LIMITS.directory_entries() {
        std::fs::write(engine.root.path.join(format!("extra-{index}")), []).unwrap();
    }
    assert!(matches!(engine.recover(NO), Err(Error::DirectoryLimit)));
}

#[test]
fn provision_keeps_the_root_recoverable_at_the_directory_limit() {
    let (_dir, engine) = fixture();
    for index in 0..LIMITS.directory_entries() {
        std::fs::write(engine.root.path.join(format!("extra-{index}")), []).unwrap();
    }
    assert_eq!(
        engine.provision(req(1, 1), 8 * BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::Capacity)
    );
    assert!(!path(&engine).exists());
    assert_eq!(
        engine.recover(NO).unwrap().len(),
        LIMITS.directory_entries()
    );
    std::fs::remove_file(engine.root.path.join("extra-0")).unwrap();
    assert!(matches!(
        engine.provision(req(2, 1), 8 * BLOCK, NO).unwrap(),
        Outcome::Provisioned(..)
    ));
    assert_eq!(state(&engine), VolumeState::Ready);
}

#[test]
fn recovery_removes_only_staging_files_it_can_prove() {
    let (_dir, engine) = fixture();
    provision(&engine);
    // Interrupt a publication after its staging file is durable.
    engine.cut.set(Some(0));
    assert!(engine.grow(req(2, 1), 16 * BLOCK, NO).is_err());
    let staged: Vec<String> = names(&engine)
        .into_iter()
        .filter(|name| name.starts_with(STAGE_PREFIX))
        .collect();
    assert_eq!(staged.len(), 1);
    let ours = engine.root.path.join(&staged[0]);
    // A copy carries the marker but not the inode it names.
    let copy = engine.root.path.join(format!("{STAGE_PREFIX}copy"));
    std::fs::copy(&ours, &copy).unwrap();
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
    set_attribute(&copy, STAGE_MARKER, &attribute(&ours, STAGE_MARKER));
    let foreign = engine.root.path.join(format!("{STAGE_PREFIX}foreign"));
    std::fs::write(&foreign, b"not ours").unwrap();
    let observed = reopen(&engine).unwrap().recover(NO).unwrap();
    assert!(!ours.exists());
    assert!(copy.is_file() && foreign.is_file());
    let unowned: Vec<_> = observed
        .iter()
        .filter(|entry| entry.state == VolumeState::Unowned)
        .filter_map(|entry| entry.unowned_name.clone())
        .collect();
    assert_eq!(
        unowned,
        [
            format!("{STAGE_PREFIX}copy").into_bytes(),
            format!("{STAGE_PREFIX}foreign").into_bytes()
        ]
    );
}

#[test]
fn published_delete_rechecks_marker_and_identity_after_a_crash() {
    let (_dir, engine) = fixture();
    provision(&engine);
    engine.cut.set(Some(3)); // The delete intent is durable, the file is intact.
    assert!(engine.delete(req(2, 1), NO).is_err());
    let disk = path(&engine);
    let original = disk.with_file_name("original");
    std::fs::rename(&disk, &original).unwrap();
    symlink(&original, &disk).unwrap();
    let restored = reopen(&engine).unwrap();
    assert_eq!(
        restored.delete(req(2, 1), NO).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(state(&restored), VolumeState::OwnershipMismatch);
    assert!(disk.symlink_metadata().unwrap().is_symlink());
    assert!(original.is_file());
}

#[test]
fn delete_detects_a_name_swapped_before_unlink() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let disk = path(&engine);
    let displaced = disk.with_file_name("displaced");
    let (from, to) = (disk.clone(), displaced.clone());
    engine.root.hooks.borrow_mut().push((
        Hook::BeforeUnlink,
        Box::new(move || {
            std::fs::rename(&from, &to).unwrap();
            std::fs::write(&from, b"substitute").unwrap();
        }),
    ));
    assert_eq!(
        engine.delete(req(2, 1), NO).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert!(displaced.is_file());
    assert_eq!(state(&engine), VolumeState::Missing);
}

#[test]
fn durable_provision_binding_reports_a_missing_file() {
    let (_dir, engine) = fixture();
    // The binding's publication is pinned but not renamed, so recovery
    // completes it. Sizing has not begun.
    engine.cut.set(Some(6));
    assert!(engine.provision(req(1, 1), BLOCK, NO).is_err());
    std::fs::remove_file(path(&engine)).unwrap();
    let restored = reopen(&engine).unwrap();
    assert_eq!(state(&restored), VolumeState::Missing);
    assert_eq!(
        restored.provision(req(1, 1), BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::Missing)
    );
    assert_eq!(
        restored.provision(req(2, 1), BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::Existing)
    );
}

#[test]
fn failed_provision_cleans_up_only_the_inode_it_created() {
    for substituted in [false, true] {
        let (_dir, engine) = fixture();
        if substituted {
            let root = engine.root.path.clone();
            engine.root.hooks.borrow_mut().push((
                Hook::VolumeMarker,
                Box::new(move || {
                    let staged = std::fs::read_dir(&root)
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| {
                            path.file_name()
                                .unwrap()
                                .as_encoded_bytes()
                                .starts_with(STAGE_PREFIX.as_bytes())
                        })
                        .unwrap();
                    std::fs::rename(&staged, root.join("displaced-volume")).unwrap();
                    std::fs::write(&staged, b"substitute").unwrap();
                }),
            ));
        }
        engine.root.faults.borrow_mut().push(Hook::VolumeMarker);
        assert!(no_space(
            &engine.provision(req(1, 1), BLOCK, NO).unwrap_err()
        ));
        assert!(!path(&engine).exists());
        let restored = reopen(&engine).unwrap();
        assert_eq!(
            restored.provision(req(1, 1), BLOCK, NO).unwrap(),
            Outcome::Refused(Refusal::Interrupted)
        );
        assert!(matches!(
            restored.provision(req(2, 1), BLOCK, NO).unwrap(),
            Outcome::Provisioned(..)
        ));
        let staged: Vec<_> = names(&restored)
            .into_iter()
            .filter(|name| name.starts_with(STAGE_PREFIX))
            .collect();
        assert_eq!(staged.len(), usize::from(substituted));
        if substituted {
            assert_eq!(
                std::fs::read(restored.root.path.join(&staged[0])).unwrap(),
                b"substitute"
            );
        }
    }
}

#[test]
fn provision_recovery_refuses_a_replacement_without_the_intent_nonce() {
    let (_dir, engine) = fixture();
    engine.cut.set(Some(4)); // Created, before the binding publication.
    assert!(engine.provision(req(1, 1), BLOCK, NO).is_err());
    std::fs::remove_file(path(&engine)).unwrap();
    std::fs::write(path(&engine), b"unowned").unwrap();
    std::fs::set_permissions(path(&engine), std::fs::Permissions::from_mode(0o600)).unwrap();
    let restored = reopen(&engine).unwrap();
    assert!(known(&restored).is_none());
    assert_eq!(
        restored.provision(req(1, 1), BLOCK, NO).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert_eq!(std::fs::read(path(&restored)).unwrap(), b"unowned");
}

#[test]
fn transaction_contention_refuses_without_changing_the_journal() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let lock = engine.root.lock().unwrap();
    assert!(matches!(engine.delete(req(2, 1), NO), Err(Error::Busy)));
    drop(lock);
    assert_eq!(state(&engine), VolumeState::Ready);
}

#[test]
fn released_locks_do_not_wait_for_inherited_descriptors() {
    // A fork between spawn and exec holds duplicates of every descriptor.
    // Released transaction and probe locks must not depend on their close.
    let (_dir, engine) = fixture();
    provision(&engine);
    let lock = engine.root.lock().unwrap();
    let inherited = lock.descriptor().try_clone().unwrap();
    drop(lock);
    assert_eq!(state(&engine), VolumeState::Ready);
    drop(inherited);
    let file = File::open(path(&engine)).unwrap();
    let probe = crate::disk::exclusive(&file).unwrap().unwrap();
    let inherited = file.try_clone().unwrap();
    drop(probe);
    let mut holder = attach(&engine);
    drop(inherited);
    assert_eq!(detach(&engine, req(3, 2), &mut holder), detached(2));
}

#[test]
fn replaced_lock_file_cannot_split_the_root() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let held = engine.root.lock().unwrap();
    std::fs::remove_file(engine.root.path.join(LOCK)).unwrap();
    assert!(matches!(reopen(&engine), Err(Error::PrivateRoot)));
    assert!(!engine.root.path.join(LOCK).exists());
    drop(held);

    // The name is replaced between this engine's open and its flock.
    let (_other, engine) = fixture();
    let lock = engine.root.path.join(LOCK);
    engine.root.hooks.borrow_mut().push((
        Hook::AfterRootFlock,
        Box::new(move || {
            let staged = lock.with_file_name("replacement");
            std::fs::write(&staged, []).unwrap();
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::rename(&staged, &lock).unwrap();
        }),
    ));
    assert!(matches!(engine.recover(NO), Err(Error::PrivateRoot)));
    // The replacement is not the lock the root pinned either.
    assert!(matches!(engine.recover(NO), Err(Error::PrivateRoot)));
}

#[test]
fn detach_requires_the_original_capability() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let mut holder = attach(&engine);
    assert_eq!(holder.identity(), id(2));
    assert_eq!(
        engine.detach(req(3, 2), None, None, NO).unwrap(),
        Outcome::Refused(Refusal::AttachmentRequired)
    );
    assert_eq!(state(&engine), VolumeState::AttachedLive);
    assert_eq!(detach(&engine, req(4, 2), &mut holder), detached(2));
}

#[test]
fn delete_requires_the_owner_marker() {
    let (_dir, engine) = fixture();
    provision(&engine);
    let disk = path(&engine);
    rustix::fs::fremovexattr(File::open(&disk).unwrap(), MARKER).unwrap();
    assert_eq!(
        engine.delete(req(2, 1), NO).unwrap(),
        Outcome::Refused(Refusal::Ownership)
    );
    assert!(disk.is_file());
}
