use crate::{
    disk::{self, boundary, stage_name, take_lock, Binding, Disk, Mark, JOURNAL},
    journal::{Deletion, Download, Journal, Request},
    Cancellation, Classification, Digest, Error, Exposure, Floors, ImageId, Limits, Observation,
    OperationId, Origin, Recovery, Revision,
};
use rustix::fs::FlockOperation;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;
use uuid::Uuid;

const CHUNK: usize = 64 * 1024;

#[derive(Clone)]
pub struct Cache(Arc<Inner>);

struct Inner {
    disk: Disk,
    limits: Limits,
    state: Mutex<State>,
}

struct State {
    mark: Mark,
    journal: Journal,
    checked: BTreeMap<ImageId, Stamp>,
    active: BTreeMap<ImageId, Active>,
    failed: bool,
}

struct Active {
    operations: BTreeSet<OperationId>,
    revision: Revision,
    flight: Arc<Flight>,
}

struct Flight {
    done: watch::Sender<Option<Result<(), Error>>>,
    cancel: Cancellation,
}

struct Waiter(Option<Arc<Flight>>);

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Some(flight) = self.0.take() {
            flight.cancel.cancel();
        }
    }
}

pub struct Pin {
    file: File,
    path: Option<PathBuf>,
}

impl Pin {
    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Stamp {
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn stamp(file: &File) -> Result<Stamp, Error> {
    let meta = file.metadata()?;
    Ok(Stamp {
        len: meta.len(),
        modified: (meta.mtime(), meta.mtime_nsec()),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

fn verify(file: &File, revision: Revision) -> Result<Stamp, Error> {
    let before = stamp(file)?;
    if before.len != revision.size {
        return Err(Error::Corrupt);
    }
    let mut sha = Sha256::new();
    let mut input = file;
    input.rewind()?;
    let len = std::io::copy(&mut input.take(revision.size), &mut sha)?;
    if len != revision.size
        || Digest(sha.finalize().into()) != revision.digest
        || stamp(file)? != before
    {
        return Err(Error::Corrupt);
    }
    input.rewind()?;
    Ok(before)
}

fn check_id(id: ImageId) -> Result<(), Error> {
    ImageId::new(id.project, id.digest).map(|_| ())
}

impl Cache {
    /// Initialize an empty, already-created private directory.
    pub fn create(path: &Path, limits: Limits) -> Result<Self, Error> {
        if !limits.valid() {
            return Err(Error::Invalid);
        }
        let (disk, _) = Disk::acquire(path, true)?;
        let journal = Journal::default();
        let mark = disk.publish(None, &journal.encode()?)?;
        Ok(Self::new(disk, limits, mark, journal))
    }

    /// Reopen an initialized root and reconcile durable intents.
    pub fn open(path: &Path, limits: Limits) -> Result<(Self, Recovery), Error> {
        if !limits.valid() {
            return Err(Error::Invalid);
        }
        let (disk, mark) = Disk::acquire(path, false)?;
        let mark = mark.ok_or(Error::JournalBehind)?;
        let journal = Journal::decode(&disk.checkpoint(mark)?)?;
        let cache = Self::new(disk, limits, mark, journal);
        let mut state = cache.lock()?;
        cache.0.disk.sync()?;
        let mut next = state.journal.clone();
        let mut changed = false;

        for work in std::mem::take(&mut next.downloads) {
            changed = true;
            if let Some(binding) = work.ready {
                let name = work.id.name();
                match cache.0.disk.owned(&name, binding) {
                    Ok(Some(file)) => match verify(&file, work.revision) {
                        Ok(_) => next.finish_fetch(work, binding, false),
                        Err(Error::Corrupt) => next.finish_fetch(work, binding, true),
                        Err(error) => return Err(error),
                    },
                    Ok(None) => match cache.0.disk.owned(&stage_name(work.stage), binding) {
                        Ok(Some(file)) => match verify(&file, work.revision) {
                            Ok(_) => match cache.0.disk.rename_blob(work.stage, &name) {
                                Ok(()) => next.finish_fetch(work, binding, false),
                                Err(Error::Unowned) => {}
                                Err(error) => return Err(error),
                            },
                            Err(Error::Corrupt) => {}
                            Err(error) => return Err(error),
                        },
                        Ok(None) | Err(Error::Unowned) => {}
                        Err(error) => return Err(error),
                    },
                    Err(Error::Unowned) => {}
                    Err(error) => return Err(error),
                }
            }
        }

        if let Some(deletion) = next.deleting.take() {
            changed = true;
            // A previous decision cannot authorize a fresh unlink after a
            // restart. Record absence, or leave the name for a fresh call.
            if !cache.0.disk.exists(&deletion.id.name())? {
                next.finish_delete(deletion);
            }
        }
        if changed {
            cache.commit(&mut state, next)?;
        }
        let recovery = cache.inventory(&state, true)?;
        drop(state);
        Ok((cache, recovery))
    }

    fn new(disk: Disk, limits: Limits, mark: Mark, journal: Journal) -> Self {
        Self(Arc::new(Inner {
            disk,
            limits,
            state: Mutex::new(State {
                mark,
                journal,
                checked: BTreeMap::new(),
                active: BTreeMap::new(),
                failed: false,
            }),
        }))
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, Error> {
        let state = self.0.state.lock().map_err(|_| Error::Journal)?;
        if state.failed {
            return Err(Error::JournalBehind);
        }
        self.0.disk.check(Some(state.mark))?;
        Ok(state)
    }

    fn commit(&self, state: &mut State, next: Journal) -> Result<(), Error> {
        match self.0.disk.publish(Some(state.mark), &next.encode()?) {
            Ok(mark) => {
                state.mark = mark;
                state.journal = next;
                Ok(())
            }
            Err(error) => {
                state.failed = true;
                Err(error)
            }
        }
    }

    fn receipt(state: &State, op: OperationId, request: &Request) -> Result<bool, Error> {
        let project = request.project();
        if op.get() <= state.journal.retired.get(&project).copied().unwrap_or(0) {
            return Err(Error::Retired);
        }
        if let Some(original) = state
            .journal
            .receipts
            .get(&project)
            .and_then(|receipts| receipts.get(&op))
        {
            return if original == request {
                Ok(true)
            } else {
                Err(Error::OperationConflict)
            };
        }
        if state.active.iter().any(|(id, active)| {
            id.project == project
                && active.operations.contains(&op)
                && *request != Request::Fetch(*id, active.revision)
        }) {
            return Err(Error::OperationConflict);
        }
        Ok(false)
    }

    fn room_for_receipt(&self, state: &State) -> Result<(), Error> {
        let reserved = state
            .active
            .values()
            .map(|active| active.operations.len())
            .sum::<usize>();
        if state.journal.receipt_cells() + reserved >= self.0.limits.receipts {
            return Err(Error::Quota);
        }
        Ok(())
    }

    /// Reconcile old operation IDs after the caller has recorded their outcomes.
    pub fn retire(&self, project: Uuid, through: OperationId) -> Result<(), Error> {
        if project.is_nil() {
            return Err(Error::Invalid);
        }
        let mut state = self.lock()?;
        if state.active.iter().any(|(id, active)| {
            id.project == project && active.operations.range(..=through).next().is_some()
        }) {
            return Err(Error::Busy);
        }
        if through.get() > state.journal.retired.get(&project).copied().unwrap_or(0) {
            let mut next = state.journal.clone();
            next.retired.insert(project, through.get());
            if let Some(receipts) = next.receipts.get_mut(&project) {
                receipts.retain(|op, _| *op > through);
                if receipts.is_empty() {
                    next.receipts.remove(&project);
                }
            }
            if next.receipt_cells() > state.journal.receipt_cells() {
                self.room_for_receipt(&state)?;
            }
            self.commit(&mut state, next)?;
        }
        Ok(())
    }

    /// Host-operator inventory. Opening a cache also returns recovered staging
    /// observations and lists discarded files separately from published images.
    pub fn inspect(&self) -> Result<Recovery, Error> {
        let state = self.lock()?;
        self.inventory(&state, false)
    }

    fn inventory(&self, state: &State, reclaim: bool) -> Result<Recovery, Error> {
        let mut observations = Vec::new();
        let mut seen = BTreeSet::<std::ffi::OsString>::new();
        for entry in &state.journal.entries {
            let name = entry.id.name();
            let classification = match self.0.disk.owned(&name, entry.binding) {
                Ok(Some(file)) => {
                    let actual = stamp(&file)?;
                    if entry.quarantined {
                        Classification::Quarantined
                    } else if state.checked.get(&entry.id) == Some(&actual) {
                        Classification::Verified
                    } else {
                        Classification::Unverified
                    }
                }
                Ok(None) => Classification::Missing,
                Err(Error::Unowned) => Classification::Unowned,
                Err(error) => return Err(error),
            };
            seen.insert(name.clone().into());
            observations.push(Observation {
                image: (classification != Classification::Unowned).then_some(entry.id),
                name: name.into(),
                state: classification,
            });
        }
        for name in self.0.disk.scan()? {
            if name == JOURNAL || seen.contains(&name) {
                continue;
            }
            if let Some(nonce) = Disk::stage_nonce(&name) {
                match self.0.disk.staging(nonce) {
                    Ok(Some(file)) => {
                        observations.push(Observation {
                            image: None,
                            name,
                            state: Classification::Staging,
                        });
                        if reclaim {
                            self.0.disk.remove(&stage_name(nonce), &file)?;
                        }
                        continue;
                    }
                    Ok(None) | Err(Error::Unowned) => {}
                    Err(error) => return Err(error),
                }
            }
            observations.push(Observation {
                image: None,
                name,
                state: Classification::Unowned,
            });
        }
        Ok(Recovery { observations })
    }

    /// Fetch or join a shared fetch. Cancelling or dropping any active waiter
    /// cancels the shared download before its publication decision.
    pub async fn fetch<O: Origin>(
        &self,
        id: ImageId,
        revision: Revision,
        op: OperationId,
        origin: Arc<O>,
        cancellation: &Cancellation,
    ) -> Result<(), Error> {
        check_id(id)?;
        if revision.digest != id.digest {
            return Err(Error::Invalid);
        }
        if cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let cache = self.clone();
        let mut waiter = tokio::task::spawn_blocking(move || cache.begin(id, revision, op, origin))
            .await
            .map_err(|_| Error::Io)??;
        let Some(flight) = waiter.0.as_ref() else {
            return Ok(());
        };
        let mut done = flight.done.subscribe();
        let ready = tokio::select! {
            result = async { done.wait_for(Option::is_some).await.map(|value| *value) } => {
                result.map_err(|_| Error::Io)?
            }
            () = cancellation.cancelled() => {
                flight.cancel.cancel();
                None
            }
        };
        let result = match ready {
            Some(result) => result,
            None => done
                .wait_for(Option::is_some)
                .await
                .map_err(|_| Error::Io)?
                .expect("completed result"),
        };
        waiter.0 = None;
        result
    }

    #[cfg(test)]
    pub(crate) fn participants(&self, id: ImageId) -> usize {
        self.lock()
            .unwrap()
            .active
            .get(&id)
            .map_or(0, |active| active.operations.len())
    }

    #[cfg(test)]
    pub(crate) fn assume_current_stamp(&self, id: ImageId) {
        let mut state = self.lock().unwrap();
        let entry = state
            .journal
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .unwrap();
        let file = self
            .0
            .disk
            .owned(&id.name(), entry.binding)
            .unwrap()
            .unwrap();
        state.checked.insert(id, stamp(&file).unwrap());
    }

    fn begin<O: Origin>(
        &self,
        id: ImageId,
        revision: Revision,
        op: OperationId,
        origin: Arc<O>,
    ) -> Result<Waiter, Error> {
        let mut state = self.lock()?;
        let request = Request::Fetch(id, revision);
        if Self::receipt(&state, op, &request)? {
            return Ok(Waiter(None));
        }
        if revision.size > self.0.limits.fetch_bytes {
            return Err(Error::Oversize);
        }
        let joining = state
            .active
            .get(&id)
            .is_some_and(|active| active.operations.contains(&op));
        if !joining {
            self.room_for_receipt(&state)?;
        }
        if let Some(active) = state.active.get_mut(&id) {
            if active.revision != revision {
                return Err(Error::OperationConflict);
            }
            active.operations.insert(op);
            return Ok(Waiter(Some(active.flight.clone())));
        }

        let mut next = state.journal.clone();
        if let Some(index) = next.entries.iter().position(|entry| entry.id == id) {
            let entry = &next.entries[index];
            if entry.revision != revision {
                return Err(Error::OperationConflict);
            }
            if entry.quarantined {
                return Err(Error::Corrupt);
            }
            if self.0.disk.owned(&id.name(), entry.binding)?.is_some() {
                next.remember(op, request);
                self.commit(&mut state, next)?;
                return Ok(Waiter(None));
            }
            if !entry.pins.is_empty() {
                return Err(Error::Pinned);
            }
            next.entries.remove(index);
            state.checked.remove(&id);
        } else if self.0.disk.exists(&id.name())? {
            return Err(Error::Unowned);
        }

        let used = next
            .entries
            .iter()
            .map(|entry| entry.revision.size)
            .chain(next.downloads.iter().map(|download| download.revision.size))
            .try_fold(revision.size, u64::checked_add)
            .ok_or(Error::Quota)?;
        if used > self.0.limits.total_bytes
            || next.entries.len() + next.downloads.len() >= self.0.limits.entries
            || next.downloads.len() >= self.0.limits.concurrent_fetches
        {
            return Err(Error::Quota);
        }
        let operations = BTreeSet::from([op]);
        let stage = Uuid::new_v4();
        next.downloads.push(Download {
            id,
            revision,
            stage,
            operations: operations.clone(),
            ready: None,
        });
        self.commit(&mut state, next)?;
        boundary("fetch-intent");
        let (file, binding) = match self.0.disk.make_stage(stage) {
            Ok(staging) => staging,
            Err(error) => {
                state.failed = true;
                return Err(error);
            }
        };
        boundary("fetch-stage");
        let flight = Arc::new(Flight {
            done: watch::Sender::new(None),
            cancel: Cancellation::default(),
        });
        state.active.insert(
            id,
            Active {
                operations,
                revision,
                flight: flight.clone(),
            },
        );
        let work = flight.clone();
        let cache = self.clone();
        tokio::spawn(async move {
            let stream = download(file, origin.as_ref(), id, revision);
            let result = tokio::select! {
                biased;
                () = work.cancel.cancelled() => Err(Error::Cancelled),
                result = tokio::time::timeout(cache.0.limits.fetch_time, stream) => result.unwrap_or(Err(Error::TimedOut)),
            };
            let signal = work.clone();
            let result =
                tokio::task::spawn_blocking(move || cache.end_fetch(id, binding, result, &signal))
                    .await
                    .unwrap_or(Err(Error::Io));
            work.done.send_replace(Some(result));
        });
        Ok(Waiter(Some(flight)))
    }

    fn end_fetch(
        &self,
        id: ImageId,
        binding: Binding,
        mut result: Result<File, Error>,
        flight: &Flight,
    ) -> Result<(), Error> {
        let mut state = self.lock()?;
        let active = state.active.remove(&id).ok_or(Error::Journal)?;
        let mut next = state.journal.clone();
        let index = next
            .downloads
            .iter()
            .position(|download| download.id == id)
            .ok_or(Error::Journal)?;
        let mut work = next.downloads[index].clone();
        if flight.cancel.is_cancelled() && result.is_ok() {
            result = Err(Error::Cancelled);
        }
        let file = match result {
            Ok(file) => file,
            Err(error) => {
                self.discard_download(&mut state, next, work.stage, index)?;
                return Err(error);
            }
        };
        boundary("fetch-verified");
        if let Err(error) = disk::flush(&file).and_then(|_| self.0.disk.sync()) {
            self.discard_download(&mut state, next, work.stage, index)?;
            return Err(error);
        }
        boundary("fetch-flushed");
        if flight.cancel.is_cancelled() {
            self.discard_download(&mut state, next, work.stage, index)?;
            return Err(Error::Cancelled);
        }
        // Verify the name again before authorizing a rename. The inode and
        // hash from this descriptor bind the verified publication intent.
        if !matches!(
            self.0.disk.owned(&stage_name(work.stage), binding),
            Ok(Some(_))
        ) {
            self.discard_download(&mut state, next, work.stage, index)?;
            return Err(Error::Unowned);
        }
        work.ready = Some(binding);
        work.operations = active.operations;
        next.downloads[index] = work.clone();
        self.commit(&mut state, next.clone())?;
        boundary("publish-intent");

        if let Err(error) = self.0.disk.rename_blob(work.stage, &id.name()) {
            if error == Error::Unowned {
                self.discard_download(&mut state, next, work.stage, index)?;
            } else {
                state.failed = true;
            }
            return Err(error);
        }
        let published = self.0.disk.owned(&id.name(), binding);
        let Ok(Some(ref published)) = published else {
            state.failed = true;
            return Err(Error::Unowned);
        };
        let observed = stamp(published)?;
        next.downloads.remove(index);
        next.finish_fetch(work, binding, false);
        self.commit(&mut state, next)?;
        state.checked.insert(id, observed);
        boundary("publish-complete");
        Ok(())
    }

    fn discard_download(
        &self,
        state: &mut State,
        mut next: Journal,
        stage: Uuid,
        index: usize,
    ) -> Result<(), Error> {
        match self.0.disk.staging(stage) {
            Ok(Some(file)) => self.0.disk.remove(&stage_name(stage), &file)?,
            Ok(None) | Err(Error::Unowned) => {}
            Err(error) => return Err(error),
        }
        next.downloads.remove(index);
        self.commit(state, next)
    }

    fn open_for_use(&self, state: &mut State, id: ImageId, force: bool) -> Result<File, Error> {
        let index = state
            .journal
            .entries
            .iter()
            .position(|entry| entry.id == id)
            .ok_or(Error::Missing)?;
        let entry = &state.journal.entries[index];
        if entry.quarantined {
            return Err(Error::Corrupt);
        }
        let mut file = self
            .0
            .disk
            .owned(&id.name(), entry.binding)?
            .ok_or(Error::Missing)?;
        take_lock(&file, FlockOperation::NonBlockingLockShared)?;
        if force || state.checked.get(&id) != Some(&stamp(&file)?) {
            match verify(&file, entry.revision) {
                Ok(stamp) => {
                    state.checked.insert(id, stamp);
                }
                Err(Error::Corrupt) => {
                    let mut next = state.journal.clone();
                    next.entries[index].quarantined = true;
                    self.commit(state, next)?;
                    state.checked.remove(&id);
                    return Err(Error::Corrupt);
                }
                Err(error) => return Err(error),
            }
        }
        file.rewind()?;
        Ok(file)
    }

    /// Pin the exact image for an execution before handing out a read capability.
    pub fn pin(
        &self,
        id: ImageId,
        execution: Uuid,
        exposure: Exposure,
        op: OperationId,
    ) -> Result<Pin, Error> {
        check_id(id)?;
        if execution.is_nil() {
            return Err(Error::Invalid);
        }
        let mut state = self.lock()?;
        let request = Request::Pin(id, execution, exposure);
        let replay = Self::receipt(&state, op, &request)?;
        let path = if exposure == Exposure::Path {
            Some(self.0.disk.expose(&id.name())?)
        } else {
            None
        };
        let file = self.open_for_use(&mut state, id, false)?;
        let mut next = state.journal.clone();
        let entry = next
            .entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or(Error::Journal)?;
        if replay {
            if !entry.pins.contains(&execution) {
                return Err(Error::Missing);
            }
        } else {
            self.room_for_receipt(&state)?;
            let over = state
                .journal
                .entries
                .iter()
                .map(|entry| entry.pins.len())
                .sum::<usize>()
                >= self.0.limits.pins;
            if entry.pins.insert(execution) && over {
                return Err(Error::Quota);
            }
            next.remember(op, request);
            self.commit(&mut state, next)?;
        }
        Ok(Pin { file, path })
    }

    /// Call after the consumer has stopped using any path-based access.
    pub fn unpin(&self, id: ImageId, execution: Uuid, op: OperationId) -> Result<(), Error> {
        check_id(id)?;
        if execution.is_nil() {
            return Err(Error::Invalid);
        }
        let mut state = self.lock()?;
        let request = Request::Unpin(id, execution);
        if Self::receipt(&state, op, &request)? {
            return Ok(());
        }
        self.room_for_receipt(&state)?;
        let mut next = state.journal.clone();
        next.entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or(Error::Missing)?
            .pins
            .remove(&execution);
        next.remember(op, request);
        self.commit(&mut state, next)
    }

    /// Always re-read the digest and persist quarantine on a mismatch.
    pub fn scrub(&self, id: ImageId) -> Result<(), Error> {
        check_id(id)?;
        let mut state = self.lock()?;
        self.open_for_use(&mut state, id, true)?;
        Ok(())
    }

    /// Collect exactly one image against a current caller-supplied reference set.
    pub fn collect(&self, id: ImageId, op: OperationId, floors: &Floors) -> Result<(), Error> {
        check_id(id)?;
        let mut state = self.lock()?;
        let request = Request::Collect(id);
        if Self::receipt(&state, op, &request)? {
            return Ok(());
        }
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &floors.referenced).map_err(|_| Error::Invalid)?;
        let floor = (floors.position.get(), Digest(hash.finalize().into()));
        if state
            .journal
            .floors
            .is_some_and(|old| floor.0 < old.0 || (floor.0 == old.0 && floor.1 != old.1))
        {
            return Err(Error::StaleFloor);
        }
        if state.journal.floors != Some(floor) {
            let mut next = state.journal.clone();
            next.floors = Some(floor);
            self.commit(&mut state, next)?;
            boundary("collect-floor");
        }
        if floors.referenced.contains(&id) {
            return Err(Error::Referenced);
        }
        let entry = state
            .journal
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .ok_or(Error::Missing)?;
        if !entry.pins.is_empty() {
            return Err(Error::Pinned);
        }
        self.room_for_receipt(&state)?;
        let file = self.0.disk.owned(&id.name(), entry.binding)?;
        if let Some(file) = &file {
            take_lock(file, FlockOperation::NonBlockingLockExclusive).map_err(|error| {
                if error == Error::Busy {
                    Error::Pinned
                } else {
                    error
                }
            })?;
        }
        let deletion = Deletion { id, operation: op };
        let mut next = state.journal.clone();
        next.deleting = Some(deletion);
        self.commit(&mut state, next.clone())?;
        boundary("collect-intent");
        if let Some(file) = file {
            if let Err(error) = self.0.disk.remove(&id.name(), &file) {
                state.failed = true;
                return Err(error);
            }
        }
        boundary("collect-unlinked");
        next.finish_delete(deletion);
        self.commit(&mut state, next)?;
        state.checked.remove(&id);
        boundary("collect-complete");
        Ok(())
    }
}

async fn download<O: Origin>(
    file: File,
    origin: &O,
    id: ImageId,
    revision: Revision,
) -> Result<File, Error> {
    let mut input = origin.open(id, revision).await?;
    let mut out = tokio::fs::File::from_std(file);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; CHUNK];
    let mut remaining = revision.size;
    loop {
        let limit = remaining.saturating_add(1).min(CHUNK as u64) as usize;
        let len = input
            .read(&mut buffer[..limit])
            .await
            .map_err(|_| Error::Origin)?;
        if len == 0 {
            break;
        }
        remaining = remaining.checked_sub(len as u64).ok_or(Error::Oversize)?;
        hash.update(&buffer[..len]);
        if revision.media == crate::MediaKind::RawDisk
            && buffer[..len].iter().all(|byte| *byte == 0)
        {
            out.seek(std::io::SeekFrom::Current(len as i64)).await?;
        } else {
            out.write_all(&buffer[..len]).await?;
        }
    }
    if remaining != 0 {
        return Err(Error::Truncated);
    }
    if Digest(hash.finalize().into()) != revision.digest {
        return Err(Error::BadDigest);
    }
    out.set_len(revision.size).await?;
    out.flush().await?;
    Ok(out.into_std().await)
}
