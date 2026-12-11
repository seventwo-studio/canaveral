use crate::{
    disk::{self, boundary, stage_name, take_lock, Binding, Disk, Mark, JOURNAL},
    journal::{Deletion, Download, Entry, Journal, Request},
    origin::Publication,
    Cancellation, Classification, Digest, Error, Exposure, Floors, ImageId, Limits, Observation,
    OperationId, Origin, ProjectUsage, Recovery, Revision,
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
    #[cfg(test)]
    hook: Mutex<Option<Hook>>,
}

#[cfg(test)]
struct Hook(&'static str, Box<dyn FnOnce() + Send>);

struct State {
    mark: Mark,
    journal: Journal,
    checked: BTreeMap<ImageId, Stamp>,
    active: BTreeMap<ImageId, Active>,
    verifying: BTreeSet<ImageId>,
    recovery_required: bool,
}

struct Active {
    operations: BTreeSet<OperationId>,
    revision: Revision,
    flight: Arc<Flight>,
}

struct Flight {
    done: watch::Sender<Option<Result<(), Error>>>,
    cancel: Arc<Publication>,
}

struct CancelOnDrop(Cancellation);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl State {
    fn usage(&self) -> BTreeMap<Uuid, ProjectUsage> {
        let mut projects = BTreeMap::<_, ProjectUsage>::new();
        for entry in &self.journal.entries {
            if self
                .journal
                .downloads
                .iter()
                .any(|work| work.id == entry.id)
            {
                continue;
            }
            let usage = projects.entry(entry.id.project).or_default();
            usage.entries += 1;
            usage.bytes = usage.bytes.saturating_add(entry.revision.size);
            usage.pins += entry.pins.len();
        }
        for work in &self.journal.downloads {
            let usage = projects.entry(work.id.project).or_default();
            usage.entries += 1;
            usage.transfers += 1;
            usage.bytes = usage.bytes.saturating_add(work.revision.size);
            usage.pending_receipts += self
                .active
                .get(&work.id)
                .map_or(work.operations.len(), |active| active.operations.len());
        }
        for (&project, receipts) in &self.journal.receipts {
            projects.entry(project).or_default().receipts = receipts.len();
        }
        for (&project, &floor) in &self.journal.retired {
            projects.entry(project).or_default().retired_through = OperationId::new(floor);
        }
        projects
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
        let mark = Self::initialize(&disk, &journal)?;
        disk.finish_initialization()?;
        disk.ensure_reserve(mark)?;
        Ok(Self::new(disk, limits, mark, journal))
    }

    /// Reopen an initialized root and reconcile durable intents.
    pub fn open(path: &Path, limits: Limits) -> Result<(Self, Recovery), Error> {
        if !limits.valid() {
            return Err(Error::Invalid);
        }
        let (disk, mark) = Disk::acquire(path, false)?;
        let (mark, journal) = match mark {
            Some(mark) => (mark, Journal::decode(&disk.checkpoint(mark, true)?)?),
            None => {
                let journal = Journal::default();
                (Self::initialize(&disk, &journal)?, journal)
            }
        };
        disk.finish_initialization()?;
        let cache = Self::new(disk, limits, mark, journal);
        let mut state = cache.lock()?;
        cache.0.disk.sync()?;
        let mut next = state.journal.clone();
        let mut changed = false;

        for entry in next
            .entries
            .iter()
            .filter(|entry| entry.quarantine.is_some())
        {
            cache.finish_quarantine(entry)?;
        }
        for work in std::mem::take(&mut next.downloads) {
            changed = true;
            if let Some(binding) = work.ready {
                let name = work.id.name();
                match cache.0.disk.owned(&name, binding) {
                    Ok(Some(file)) => match verify(&file, work.revision) {
                        Ok(_) => next.finish_fetch(work, binding, None),
                        Err(Error::Corrupt) => {
                            next.finish_fetch(work, binding, Some(Uuid::new_v4()));
                        }
                        Err(error) => return Err(error),
                    },
                    Ok(None) => match cache.0.disk.owned(&stage_name(work.stage), binding) {
                        Ok(Some(file)) => match verify(&file, work.revision) {
                            Ok(_) => match cache.0.disk.rename_blob(work.stage, &name) {
                                Ok(()) => next.finish_fetch(work, binding, None),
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
            let entry = next
                .entries
                .iter()
                .find(|entry| entry.id == deletion.id)
                .ok_or(Error::Journal)?;
            if !cache.0.disk.exists(&entry.name())? {
                next.finish_delete(deletion);
            }
        }

        // All Ready stages have either moved or been refused. The selected
        // checkpoint has also been resolved, so its obsolete stages are safe to remove.
        let abandoned = Self::reclaim_stages(&cache.0.disk)?;
        if changed {
            let bytes = next.encode()?;
            let disk = &cache.0.disk;
            let mark = disk.publish(Some(state.mark), &bytes, true, || true)?;
            state.mark = mark;
            state.journal = next;
            for entry in state
                .journal
                .entries
                .iter()
                .filter(|entry| entry.quarantine.is_some())
            {
                cache.finish_quarantine(entry)?;
            }
        }
        cache.0.disk.restore_reserve(state.mark)?;
        let mut recovery = cache.inventory(&state)?;
        recovery.observations.extend(abandoned);
        drop(state);
        Ok((cache, recovery))
    }

    fn initialize(disk: &Disk, journal: &Journal) -> Result<Mark, Error> {
        Self::reclaim_stages(disk)?;
        disk.publish(None, &journal.encode()?, false, || true)
    }

    fn reclaim_stages(disk: &Disk) -> Result<Vec<Observation>, Error> {
        let mut abandoned = Vec::new();
        for name in disk.scan()? {
            let Some(nonce) = Disk::stage_nonce(&name) else {
                continue;
            };
            match disk.staging(nonce) {
                Ok(Some(file)) => {
                    disk.remove(&stage_name(nonce), file)?;
                    abandoned.push(Observation {
                        image: None,
                        name,
                        state: Classification::Staging,
                        pins: BTreeSet::new(),
                    });
                }
                Ok(None) | Err(Error::Unowned) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(abandoned)
    }

    fn finish_quarantine(&self, entry: &Entry) -> Result<(), Error> {
        self.0
            .disk
            .quarantine(&entry.id.name(), &entry.name(), entry.binding)
    }

    fn new(disk: Disk, limits: Limits, mark: Mark, journal: Journal) -> Self {
        Self(Arc::new(Inner {
            disk,
            limits,
            #[cfg(test)]
            hook: Mutex::new(None),
            state: Mutex::new(State {
                mark,
                journal,
                checked: BTreeMap::new(),
                active: BTreeMap::new(),
                verifying: BTreeSet::new(),
                recovery_required: false,
            }),
        }))
    }

    #[cfg(test)]
    pub(crate) fn at_point(&self, point: &'static str, hook: impl FnOnce() + Send + 'static) {
        *self.0.hook.lock().unwrap() = Some(Hook(point, Box::new(hook)));
    }

    fn boundary(&self, point: &str) {
        boundary(point);
        #[cfg(test)]
        {
            let mut configured = self.0.hook.lock().unwrap();
            if configured.as_ref().is_some_and(|hook| hook.0 == point) {
                let Hook(_, run) = configured.take().unwrap();
                drop(configured);
                run();
            }
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, Error> {
        let state = self.0.state.lock().map_err(|_| Error::Journal)?;
        if state.recovery_required {
            return Err(Error::RecoveryRequired);
        }
        self.0.disk.check(Some(state.mark))?;
        Ok(state)
    }

    fn commit(&self, state: &mut State, next: Journal) -> Result<(), Error> {
        self.commit_claiming(state, next, false, || true)
    }

    fn commit_claiming(
        &self,
        state: &mut State,
        next: Journal,
        use_reserve: bool,
        claim: impl FnOnce() -> bool,
    ) -> Result<(), Error> {
        match self
            .0
            .disk
            .publish(Some(state.mark), &next.encode()?, use_reserve, claim)
        {
            Ok(mark) => {
                state.mark = mark;
                state.journal = next;
                Ok(())
            }
            Err(error) => {
                if error == Error::RecoveryRequired {
                    state.recovery_required = true;
                }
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

    fn room_for_receipts(&self, state: &State, project: Uuid, added: usize) -> Result<(), Error> {
        let usage = state.usage();
        let cells = |usage: &ProjectUsage| usage.receipts + usage.pending_receipts + usage.pins;
        if usage.values().map(cells).sum::<usize>() + added > self.0.limits.receipts
            || usage.get(&project).map_or(0, cells) + added > self.0.limits.per_project.receipts
        {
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
            if !state.journal.retired.contains_key(&project)
                && state.journal.retired.len() >= self.0.limits.retirement_floors
            {
                return Err(Error::Quota);
            }
            let mut next = state.journal.clone();
            next.retired.insert(project, through.get());
            if let Some(receipts) = next.receipts.get_mut(&project) {
                receipts.retain(|op, _| *op > through);
                if receipts.is_empty() {
                    next.receipts.remove(&project);
                }
            }
            self.commit(&mut state, next)?;
        }
        Ok(())
    }

    /// Forget a decommissioned project's replay floor. The daemon must hold
    /// a durable tombstone and exclusive admission/drain fence for this project,
    /// permanently excluding every old operation and reuse of the project UUID.
    pub fn forget_project(&self, project: Uuid) -> Result<(), Error> {
        if project.is_nil() {
            return Err(Error::Invalid);
        }
        let mut state = self.lock()?;
        if state.usage().get(&project).is_some_and(|usage| {
            usage.entries != 0 || usage.receipts != 0 || usage.pending_receipts != 0
        }) {
            return Err(Error::Busy);
        }
        let mut next = state.journal.clone();
        if next.retired.remove(&project).is_some() {
            self.commit(&mut state, next)?;
        }
        Ok(())
    }

    /// Host-operator inventory. Opening a cache also returns recovered staging
    /// observations and lists discarded files separately from published images.
    pub fn inspect(&self) -> Result<Recovery, Error> {
        let state = self.lock()?;
        self.inventory(&state)
    }

    fn inventory(&self, state: &State) -> Result<Recovery, Error> {
        let mut observations = Vec::new();
        let mut seen = BTreeSet::<std::ffi::OsString>::new();
        for entry in &state.journal.entries {
            let name = entry.name();
            let classification = if entry.quarantine.is_some() {
                Classification::Quarantined
            } else {
                match self.0.disk.owned(&name, entry.binding) {
                    Ok(Some(file)) if state.checked.get(&entry.id) == Some(&stamp(&file)?) => {
                        Classification::Verified
                    }
                    Ok(Some(_)) => Classification::Unverified,
                    Ok(None) => Classification::Missing,
                    Err(Error::Unowned) => Classification::Unowned,
                    Err(error) => return Err(error),
                }
            };
            if classification != Classification::Quarantined
                || matches!(self.0.disk.owned(&name, entry.binding), Ok(Some(_)))
            {
                seen.insert(name.clone().into());
            }
            observations.push(Observation {
                image: Some(entry.id),
                name: name.into(),
                state: classification,
                pins: entry.pins.clone(),
            });
        }
        for name in self.0.disk.scan()? {
            if name == JOURNAL || seen.contains(&name) {
                continue;
            }
            if let Some(nonce) = Disk::stage_nonce(&name) {
                match self.0.disk.staging(nonce) {
                    Ok(Some(_)) => {
                        observations.push(Observation {
                            image: None,
                            name,
                            state: Classification::Staging,
                            pins: BTreeSet::new(),
                        });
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
                pins: BTreeSet::new(),
            });
        }
        Ok(Recovery {
            observations,
            projects: state.usage(),
        })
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
        let source = cancellation.clone();
        // The caller can drop this future while the blocking admission task
        // is still returning the flight. Its cancellation must already exist.
        let drop_guard = CancelOnDrop(Cancellation::default());
        let dropped = drop_guard.0.clone();
        let flight = tokio::task::spawn_blocking(move || {
            let result = cache.begin(id, revision, op, origin, [&source, &dropped]);
            #[cfg(test)]
            cache.boundary("fetch-waiter");
            result
        })
        .await
        .map_err(|_| Error::Io)??;
        let Some(flight) = flight else {
            return Ok(());
        };
        flight
            .done
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::Io)?
            .expect("completed result")
    }

    #[cfg(test)]
    pub(crate) fn test_fetch_admission<O: Origin>(
        &self,
        id: ImageId,
        revision: Revision,
        op: OperationId,
        origin: Arc<O>,
    ) -> Result<(), Error> {
        let cancellation = Cancellation::default();
        self.begin(id, revision, op, origin, [&cancellation; 2])
            .map(|_| ())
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
        cancellations: [&Cancellation; 2],
    ) -> Result<Option<Arc<Flight>>, Error> {
        let mut state = self.lock()?;
        if cancellations.iter().any(|source| source.is_cancelled()) {
            return Err(Error::Cancelled);
        }
        let request = Request::Fetch(id, revision);
        if Self::receipt(&state, op, &request)? {
            return Ok(None);
        }
        if !self.0.disk.has_reserve()? {
            self.restore_after_relief(&mut state, Ok(()))?;
            if !self.0.disk.has_reserve()? {
                return Err(Error::DiskFull);
            }
        }
        if revision.size > self.0.limits.fetch_bytes {
            return Err(Error::Oversize);
        }
        let joining = state
            .active
            .get(&id)
            .is_some_and(|active| active.operations.contains(&op));
        if !joining {
            self.room_for_receipts(&state, id.project, 1)?;
        }
        if let Some(active) = state.active.get_mut(&id) {
            if active.revision != revision {
                return Err(Error::OperationConflict);
            }
            for source in cancellations {
                source.link(&active.flight.cancel);
            }
            active.operations.insert(op);
            return Ok(Some(active.flight.clone()));
        }

        if state.verifying.contains(&id) {
            return Err(Error::Busy);
        }
        let mut next = state.journal.clone();
        let mut repair = None;
        if let Some(index) = next.entries.iter().position(|entry| entry.id == id) {
            let entry = &next.entries[index];
            if entry.revision != revision {
                return Err(Error::OperationConflict);
            }
            if entry.quarantine.is_some() {
                if !entry.pins.is_empty() {
                    return Err(Error::Pinned);
                }
                self.finish_quarantine(entry)?;
                let name = entry.name();
                if let Some(file) = self.0.disk.owned(&name, entry.binding)? {
                    Self::lock_for_removal(&file)?;
                    repair = Some((name, file));
                }
            } else {
                if self.0.disk.owned(&id.name(), entry.binding)?.is_some() {
                    next.remember(op, request);
                    self.commit(&mut state, next)?;
                    return Ok(None);
                }
                if !entry.pins.is_empty() {
                    return Err(Error::Pinned);
                }
                next.entries.remove(index);
            }
            state.checked.remove(&id);
        } else if self.0.disk.exists(&id.name())? {
            return Err(Error::Unowned);
        }

        let usage = state.usage();
        let local = usage.get(&id.project).cloned().unwrap_or_default();
        let replacing = state.journal.entries.iter().any(|entry| entry.id == id);
        let added_bytes = if replacing { 0 } else { revision.size };
        let added_entries = usize::from(!replacing);
        let max = self.0.limits;
        let shared_bytes = usage
            .values()
            .try_fold(added_bytes, |total, used| total.checked_add(used.bytes));
        let project_bytes = local.bytes.checked_add(added_bytes);
        if shared_bytes.is_none_or(|bytes| bytes > max.total_bytes)
            || project_bytes.is_none_or(|bytes| bytes > max.per_project.total_bytes)
            || usage.values().map(|used| used.entries).sum::<usize>() + added_entries > max.entries
            || local.entries + added_entries > max.per_project.entries
            || state.journal.downloads.len() >= max.concurrent_fetches
            || local.transfers >= max.per_project.concurrent_fetches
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
        if let Some((name, file)) = repair {
            if self.0.disk.remove(&name, file).is_err() {
                state.recovery_required = true;
                return Err(Error::RecoveryRequired);
            }
            boundary("repair-unlinked");
        }
        let (file, binding) = match self.0.disk.make_stage(stage) {
            Ok(staging) => staging,
            Err(error) => {
                let mut next = state.journal.clone();
                let index = next
                    .downloads
                    .iter()
                    .position(|work| work.id == id)
                    .ok_or(Error::Journal)?;
                if self
                    .discard_download(&mut state, &mut next, stage, index)
                    .is_err()
                {
                    state.recovery_required = true;
                    return Err(Error::RecoveryRequired);
                }
                return Err(error);
            }
        };
        boundary("fetch-stage");
        let flight = Arc::new(Flight {
            done: watch::Sender::new(None),
            cancel: Arc::new(Publication::default()),
        });
        for source in cancellations {
            source.link(&flight.cancel);
        }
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
            let result = tokio::task::spawn_blocking(move || {
                cache.end_fetch(id, revision, binding, result, &signal)
            })
            .await
            .unwrap_or(Err(Error::Io));
            work.done.send_replace(Some(result));
        });
        Ok(Some(flight))
    }

    fn end_fetch(
        &self,
        id: ImageId,
        revision: Revision,
        binding: Binding,
        result: Result<File, Error>,
        flight: &Flight,
    ) -> Result<(), Error> {
        // Flush and re-read the staged descriptor while other projects use the
        // root. The active transfer retains both quotas and operation IDs.
        let result = result.and_then(|file| {
            self.boundary("fetch-verified");
            disk::flush(&file)?;
            self.0.disk.sync()?;
            self.boundary("fetch-flushed");
            verify(&file, revision)
        });

        let mut state = self.0.state.lock().map_err(|_| Error::RecoveryRequired)?;
        let result = if state.recovery_required {
            Err(Error::RecoveryRequired)
        } else {
            self.0.disk.check(Some(state.mark)).and_then(|()| {
                self.finish_download(&mut state, id, binding, result, &flight.cancel)
            })
        };
        state.active.remove(&id);
        if state.journal.downloads.iter().any(|work| work.id == id) {
            state.recovery_required = true;
            return Err(Error::RecoveryRequired);
        }
        result
    }

    fn finish_download(
        &self,
        state: &mut State,
        id: ImageId,
        binding: Binding,
        result: Result<Stamp, Error>,
        publication: &Publication,
    ) -> Result<(), Error> {
        let mut next = state.journal.clone();
        let index = next
            .downloads
            .iter()
            .position(|download| download.id == id)
            .ok_or(Error::Journal)?;
        let mut work = next.downloads[index].clone();
        let verified = match result {
            Ok(verified) if !publication.is_cancelled() => verified,
            result => {
                self.discard_download(state, &mut next, work.stage, index)?;
                return Err(result.err().unwrap_or(Error::Cancelled));
            }
        };
        let staged = self.0.disk.owned(&stage_name(work.stage), binding);
        if !matches!(staged, Ok(Some(ref file)) if stamp(file)? == verified) {
            self.discard_download(state, &mut next, work.stage, index)?;
            return Err(Error::Unowned);
        }
        work.ready = Some(binding);
        work.operations = state
            .active
            .get(&id)
            .ok_or(Error::Journal)?
            .operations
            .clone();
        next.downloads[index] = work.clone();
        match self.commit_claiming(state, next.clone(), false, || {
            self.boundary("fetch-claim");
            publication.claim()
        }) {
            Ok(()) => {}
            Err(Error::Cancelled) => {
                self.discard_download(state, &mut next, work.stage, index)?;
                return Err(Error::Cancelled);
            }
            Err(error) => return Err(error),
        }
        self.boundary("publish-intent");

        if let Err(error) = self.0.disk.rename_blob(work.stage, &id.name()) {
            if error == Error::Unowned {
                self.discard_download(state, &mut next, work.stage, index)?;
            }
            return Err(error);
        }
        let published = self
            .0
            .disk
            .owned(&id.name(), binding)?
            .ok_or(Error::Unowned)?;
        let observed = stamp(&published)?;
        // A rename can change ctime. The verified inode, length and
        // modification time must still match.
        if (observed.len, observed.modified) != (verified.len, verified.modified) {
            return Err(Error::Corrupt);
        }
        next.downloads.remove(index);
        next.finish_fetch(work, binding, None);
        self.commit(state, next)?;
        state.checked.insert(id, observed);
        boundary("publish-complete");
        Ok(())
    }

    fn discard_download(
        &self,
        state: &mut State,
        next: &mut Journal,
        stage: Uuid,
        index: usize,
    ) -> Result<(), Error> {
        match self.0.disk.staging(stage) {
            Ok(Some(file)) => self.0.disk.remove(&stage_name(stage), file)?,
            Ok(None) | Err(Error::Unowned) => {}
            Err(error) => return Err(error),
        }
        next.downloads.remove(index);
        self.commit(state, std::mem::take(next))
    }

    fn open_for_use<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        id: ImageId,
        force: bool,
    ) -> Result<(MutexGuard<'a, State>, File), Error> {
        let index = state
            .journal
            .entries
            .iter()
            .position(|entry| entry.id == id)
            .ok_or(Error::Missing)?;
        let entry = &state.journal.entries[index];
        if entry.quarantine.is_some() {
            return Err(Error::Corrupt);
        }
        let binding = entry.binding;
        let revision = entry.revision;
        let mut file = self
            .0
            .disk
            .owned(&id.name(), binding)?
            .ok_or(Error::Missing)?;
        take_lock(&file, FlockOperation::NonBlockingLockShared)?;
        let before = stamp(&file)?;
        if state.verifying.contains(&id) {
            return Err(Error::Busy);
        }
        if force || state.checked.get(&id) != Some(&before) {
            state.verifying.insert(id);
            drop(state);
            self.boundary("verify-begin");
            let result = verify(&file, revision);

            state = self.0.state.lock().map_err(|_| Error::RecoveryRequired)?;
            state.verifying.remove(&id);
            if state.recovery_required {
                return Err(Error::RecoveryRequired);
            }
            self.0.disk.check(Some(state.mark))?;
            let current = self
                .0
                .disk
                .owned(&id.name(), binding)?
                .ok_or(Error::Missing)?;
            if stamp(&current)? != before {
                return Err(Error::Busy);
            }
            match result {
                Ok(verified) if verified == before => {
                    state.checked.insert(id, verified);
                }
                Ok(_) => return Err(Error::Busy),
                Err(Error::Corrupt) => {
                    let mut next = state.journal.clone();
                    let entry = next
                        .entries
                        .iter_mut()
                        .find(|entry| entry.id == id)
                        .ok_or(Error::Journal)?;
                    entry.quarantine = Some(Uuid::new_v4());
                    let entry = entry.clone();
                    state.checked.remove(&id);
                    if self.commit(&mut state, next).is_err() {
                        state.recovery_required = true;
                        return Err(Error::RecoveryRequired);
                    }
                    self.boundary("quarantine-intent");
                    if self.finish_quarantine(&entry).is_err() {
                        state.recovery_required = true;
                        return Err(Error::RecoveryRequired);
                    }
                    return Err(Error::Corrupt);
                }
                Err(error) => return Err(error),
            }
        }
        file.rewind()?;
        Ok((state, file))
    }

    fn lock_for_removal(file: &File) -> Result<(), Error> {
        take_lock(file, FlockOperation::NonBlockingLockExclusive).map_err(|error| {
            if error == Error::Busy {
                Error::Pinned
            } else {
                error
            }
        })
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
        let state = self.lock()?;
        let request = Request::Pin(id, execution, exposure);
        Self::receipt(&state, op, &request)?;
        let path = if exposure == Exposure::Path {
            Some(self.0.disk.expose(&id.name())?)
        } else {
            None
        };
        let (mut state, file) = self.open_for_use(state, id, false)?;
        let replay = Self::receipt(&state, op, &request)?;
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
            let fresh = entry.pins.insert(execution);
            self.room_for_receipts(&state, id.project, 1 + usize::from(fresh))?;
            let usage = state.usage();
            if fresh
                && (usage.values().map(|used| used.pins).sum::<usize>() >= self.0.limits.pins
                    || usage.get(&id.project).map_or(0, |used| used.pins)
                        >= self.0.limits.per_project.pins)
            {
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
            return self.restore_after_relief(&mut state, Ok(()));
        }
        let mut next = state.journal.clone();
        let entry = next
            .entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or(Error::Missing)?;
        if !entry.pins.remove(&execution) {
            return Err(Error::Missing);
        }
        // A durable pin reserves exactly the receipt cell its release needs.
        next.remember(op, request);
        let result = self.commit_claiming(&mut state, next, true, || true);
        self.restore_after_relief(&mut state, result)
    }

    /// Always re-read the digest and persist quarantine on a mismatch.
    pub fn scrub(&self, id: ImageId) -> Result<(), Error> {
        check_id(id)?;
        let state = self.lock()?;
        drop(self.open_for_use(state, id, true)?);
        Ok(())
    }

    /// Collect exactly one image against a current caller-supplied reference set.
    pub fn collect(&self, id: ImageId, op: OperationId, floors: &Floors) -> Result<(), Error> {
        check_id(id)?;
        let mut state = self.lock()?;
        let result = self.collect_locked(&mut state, id, op, floors);
        self.restore_after_relief(&mut state, result)
    }

    fn restore_after_relief(
        &self,
        state: &mut State,
        result: Result<(), Error>,
    ) -> Result<(), Error> {
        if !state.recovery_required {
            if let Err(error) = self.0.disk.restore_reserve(state.mark) {
                if error == Error::RecoveryRequired {
                    state.recovery_required = true;
                }
                return Err(error);
            }
        }
        result
    }

    fn collect_locked(
        &self,
        state: &mut State,
        id: ImageId,
        op: OperationId,
        floors: &Floors,
    ) -> Result<(), Error> {
        let request = Request::Collect(id);
        if Self::receipt(state, op, &request)? {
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
            self.commit_claiming(state, next, true, || true)?;
            boundary("collect-floor");
        }
        if floors.referenced.contains(&id) {
            return Err(Error::Referenced);
        }
        if state.active.contains_key(&id) {
            return Err(Error::Busy);
        }
        let entry = state
            .journal
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .ok_or(Error::Missing)?;
        if !entry.pins.is_empty() || state.verifying.contains(&id) {
            return Err(Error::Pinned);
        }
        self.room_for_receipts(state, id.project, 1)?;
        let name = entry.name();
        let file = self.0.disk.owned(&name, entry.binding)?;
        if let Some(file) = &file {
            Self::lock_for_removal(file)?;
        }
        let deletion = Deletion { id, operation: op };
        let mut next = state.journal.clone();
        next.deleting = Some(deletion);
        self.commit_claiming(state, next.clone(), true, || true)?;
        boundary("collect-intent");
        if let Some(file) = file {
            if self.0.disk.remove(&name, file).is_err() {
                state.recovery_required = true;
                return Err(Error::RecoveryRequired);
            }
        }
        boundary("collect-unlinked");
        next.finish_delete(deletion);
        if self.commit_claiming(state, next, true, || true).is_err() {
            state.recovery_required = true;
            return Err(Error::RecoveryRequired);
        }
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
