use crate::renewal::{ConfigurationInput, Journal, RenewalPolicy};
use crate::{
    AppliedPlacement, Deadline, EmergencyStopResult, Placement, ProtectedLeaseExpired, Report,
    Request, Target,
};
use canaveral_vm::SupervisorToken;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::PathBuf,
};

const MAGIC: &[u8; 4] = b"CNVS";
// Version 4 stores displaced runs as a set and derives execution bounds from halt proof.
// Version 5 adds the supervisor token that scopes every driver mutation.
// Version 6 retains monotonic renewal floors across interrupted record publication.
const VERSION: u8 = 6;
const HEADER: usize = MAGIC.len() + 1 + 32;
const MAX_SIZE: usize = 1024 * 1024;
pub const EXPIRY_BATCH: usize = 32;
const DIGEST_SIZE: usize = 32;
const TRANSITION_MAGIC: &[u8; 4] = b"CNVT";

pub(crate) fn expiry_order(expiry: ProtectedLeaseExpired) -> (u64, crate::Instant, uuid::Uuid) {
    (expiry.origin.supervisor, expiry.due, expiry.execution)
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
struct Floor {
    placement: Placement,
    admitted: bool,
    required_revocation: u64,
    applied_revocation: u64,
    process_counter: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renewal_policy: Option<RenewalPolicy>,
    #[serde(default)]
    renewal_term: u64,
    #[serde(default)]
    renewal_disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_expiry: Option<ProtectedLeaseExpired>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_expiry: Option<ProtectedLeaseExpired>,
}

impl From<&Record> for Floor {
    fn from(record: &Record) -> Self {
        Self {
            placement: record.placement,
            admitted: record.admitted,
            required_revocation: record.required_revocation,
            applied_revocation: record.applied_revocation,
            process_counter: record.process_counter,
            renewal_policy: record.renewal_policy,
            renewal_term: record.renewal_term,
            renewal_disabled: record.renewal_disabled,
            last_expiry: record
                .last_report
                .as_ref()
                .and_then(|report| report.protected_lease_expired),
            pending_expiry: record.pending_expiry,
        }
    }
}

impl Floor {
    fn permits(self, next: Self) -> bool {
        next.placement.epoch >= self.placement.epoch
            && next.placement.incarnation >= self.placement.incarnation
            && next.placement.generation >= self.placement.generation
            && next.process_counter >= self.process_counter
            && (next.placement.epoch != self.placement.epoch
                || (next.required_revocation >= self.required_revocation
                    && next.applied_revocation >= self.applied_revocation
                    && next.renewal_term >= self.renewal_term
                    && (!self.renewal_disabled || next.renewal_disabled)
                    && self
                        .renewal_policy
                        .is_none_or(|policy| next.renewal_policy == Some(policy))))
            && (self.admitted
                || !next.admitted
                || next.placement != self.placement
                || next.applied_revocation > self.required_revocation.max(self.applied_revocation))
    }

    fn recover(self, record: &mut Record) {
        record.placement = self.placement;
        record.admitted = self.admitted;
        record.required_revocation = self.required_revocation;
        record.applied_revocation = self.applied_revocation;
        record.process_counter = self.process_counter;
        record.renewal_policy = self.renewal_policy;
        record.renewal_term = self.renewal_term;
        record.renewal_disabled = self.renewal_disabled;
        record.renewal_journal = None;
        record.pending_expiry = self.pending_expiry;
        if let Some(report) = &mut record.last_report {
            report.protected_lease_expired = self.last_expiry;
        }
        // The predecessor contributes identity and physical inventory evidence.
        // Its request, admission proof and deadline cannot authorize this floor.
        record.caught_up = false;
        record.outstanding = None;
        record.request = None;
        record.duration_ns = 0;
        record.deadline = None;
    }
}

#[derive(Deserialize, Serialize)]
struct TransitionReceipt {
    previous: [u8; DIGEST_SIZE],
    next: [u8; DIGEST_SIZE],
    floor: Floor,
}

impl TransitionReceipt {
    fn encode(&self) -> Result<Vec<u8>, RecordError> {
        let payload = serde_json::to_vec(self).map_err(|_| RecordError::Malformed)?;
        let mut bytes = TRANSITION_MAGIC.to_vec();
        bytes.extend_from_slice(&Sha256::digest(&payload));
        bytes.extend_from_slice(&payload);
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self, RecordError> {
        let body = bytes
            .strip_prefix(TRANSITION_MAGIC)
            .ok_or(RecordError::ReceiptMismatch)?;
        let (checksum, payload) = body
            .split_at_checked(DIGEST_SIZE)
            .ok_or(RecordError::ReceiptMismatch)?;
        if checksum != &Sha256::digest(payload)[..] {
            return Err(RecordError::ReceiptMismatch);
        }
        serde_json::from_slice(payload).map_err(|_| RecordError::ReceiptMismatch)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Record {
    /// Secret capability for this workload's protected VM instance. It is
    /// issued at first placement and carried unchanged by every update.
    pub supervisor_token: SupervisorToken,
    pub target: Target,
    pub placement: Placement,
    pub admitted: bool,
    pub required_revocation: u64,
    pub applied_revocation: u64,
    pub caught_up: bool,
    pub process_counter: u64,
    pub outstanding: Option<Request>,
    pub request: Option<Request>,
    pub duration_ns: u64,
    pub deadline: Option<Deadline>,
    pub last_report: Option<Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) renewal_policy: Option<RenewalPolicy>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) renewal_term: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) renewal_disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) renewal_journal: Option<Journal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_expiry: Option<ProtectedLeaseExpired>,
}

#[derive(Debug)]
pub enum RecordError {
    Io(io::Error),
    Malformed,
    UnsupportedVersion(u8),
    Checksum,
    ReceiptMismatch,
}

impl From<io::Error> for RecordError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn is_zero(number: &u64) -> bool {
    *number == 0
}

fn is_false(value: &bool) -> bool {
    !value
}

impl Record {
    pub fn encode(&self) -> Result<Vec<u8>, RecordError> {
        if !self.valid() {
            return Err(RecordError::Malformed);
        }
        let payload = serde_json::to_vec(self).map_err(|_| RecordError::Malformed)?;
        if payload.len() > MAX_SIZE - HEADER {
            return Err(RecordError::Malformed);
        }
        let mut bytes = Vec::with_capacity(HEADER + payload.len());
        bytes.extend_from_slice(MAGIC);
        bytes.push(VERSION);
        bytes.extend_from_slice(&Sha256::digest(&payload));
        bytes.extend_from_slice(&payload);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, RecordError> {
        let record: Self = serde_json::from_slice(Self::checksummed(bytes)?)
            .map_err(|_| RecordError::Malformed)?;
        if !record.valid() {
            return Err(RecordError::Malformed);
        }
        Ok(record)
    }

    /// Read only the target and token of a current-version record whose
    /// checksum matches, without any evidence or rollback check.
    pub fn containment(bytes: &[u8]) -> Result<Containment, RecordError> {
        serde_json::from_slice(Self::checksummed(bytes)?).map_err(|_| RecordError::Malformed)
    }

    fn checksummed(bytes: &[u8]) -> Result<&[u8], RecordError> {
        if bytes.len() < HEADER || bytes.len() > MAX_SIZE || !bytes.starts_with(MAGIC) {
            return Err(RecordError::Malformed);
        }
        let version = bytes[MAGIC.len()];
        if version != VERSION {
            return Err(RecordError::UnsupportedVersion(version));
        }
        let (header, payload) = bytes.split_at(HEADER);
        if Sha256::digest(payload)[..] != header[MAGIC.len() + 1..] {
            return Err(RecordError::Checksum);
        }
        Ok(payload)
    }

    pub(crate) fn valid(&self) -> bool {
        self.last_report.as_ref().is_none_or(|report| {
            let mut generations = std::collections::HashSet::new();
            report.target == self.target
                && report.origin.supervisor <= self.process_counter
                && (report.emergency_stop.is_some() || report.emergency_generation.is_none())
                && (report.emergency_stop
                    != Some(EmergencyStopResult::Driver(
                        canaveral_vm::StopOutcome::Stopped,
                    ))
                    || report.emergency_generation.is_some())
                && report.inventory.valid()
                && report.inventory.clock_floor() <= Some(report.clock_floor)
                && report.authority.is_none_or(|deadline| deadline.valid())
                && report.superseded.iter().all(|run| {
                    run.valid()
                        && run.clock_floor() <= Some(report.clock_floor)
                        && run.state() == canaveral_vm::VmState::Unknown
                        && run.generation().is_some_and(|generation| {
                            Some(generation) != report.inventory.generation()
                                && generations.insert(generation)
                        })
                })
        }) && self.deadline.is_none_or(|deadline| {
            deadline.valid()
                && self
                    .request
                    .is_some_and(|request| request.sent == deadline.sent)
                && deadline.duration_ns == self.duration_ns
        })
    }
}

/// The part of a record the binding may use to contain a surviving run when
/// `Store::load` refuses the record.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub struct Containment {
    pub target: Target,
    pub supervisor_token: SupervisorToken,
}

/// A successful save means the new record is durable, including its name.
/// A single supervisor owns the trusted directory and is the only writer.
pub trait Store {
    fn load(&self) -> Result<Record, RecordError>;
    fn save(&mut self, record: &Record) -> Result<(), RecordError>;
    /// Read the target and token of the current record without the rollback
    /// and evidence checks of `load`; the format version and checksum still
    /// apply. The token never changes after provisioning, so the binding may
    /// use it to observe, pause and stop a surviving run when `load` refuses
    /// the record. It never grants authority from it.
    fn containment(&self) -> Result<Containment, RecordError> {
        self.load().map(|record| Containment {
            target: record.target,
            supervisor_token: record.supervisor_token,
        })
    }
    /// Idempotently persist an occurrence keyed by execution, independently
    /// of the replaceable authority record.
    fn save_expiry(&mut self, expiry: ProtectedLeaseExpired) -> Result<(), RecordError>;
    /// Fetch at most one batch, oldest first.
    fn load_expiries(&self) -> Result<Vec<ProtectedLeaseExpired>, RecordError>;
    /// Acknowledge a contiguous prefix of the current batch after consumption.
    fn acknowledge_expiries(&mut self, through: ProtectedLeaseExpired) -> Result<(), RecordError>;
}

/// One-use capability issued by the placement path for a newly placed workload.
/// Recreating it for an existing placement requires operator reprovisioning.
/// The placement path issues the token, provisions this record, and only then
/// prepares the VM through `Driver::for_supervisor` with the same token.
pub struct FirstPlacement {
    placement: AppliedPlacement,
    owner: SupervisorToken,
    renewal_policy: Option<RenewalPolicy>,
}

impl FirstPlacement {
    pub fn from_verified_new_placement(
        placement: AppliedPlacement,
        owner: SupervisorToken,
    ) -> Self {
        Self {
            placement,
            owner,
            renewal_policy: None,
        }
    }

    /// Pin the authenticated configuration while provisioning the placement,
    /// before renewal traffic can reach its binding.
    pub fn with_renewal_configuration(
        mut self,
        config: ConfigurationInput<'_>,
    ) -> Result<Self, RecordError> {
        let identity = config
            .verify()
            .map_err(|_| RecordError::ReceiptMismatch)?
            .identity();
        if identity.installation != self.placement.target.installation
            || identity.epoch != self.placement.placement.epoch
        {
            return Err(RecordError::ReceiptMismatch);
        }
        self.renewal_policy = Some(identity.policy);
        Ok(self)
    }

    pub fn initial_record(self) -> Record {
        Record {
            supervisor_token: self.owner,
            target: self.placement.target,
            placement: self.placement.placement,
            admitted: true,
            required_revocation: 0,
            applied_revocation: 0,
            caught_up: false,
            process_counter: 0,
            outstanding: None,
            request: None,
            duration_ns: 0,
            deadline: None,
            last_report: None,
            renewal_policy: self.renewal_policy,
            renewal_term: 0,
            renewal_disabled: false,
            renewal_journal: None,
            pending_expiry: None,
        }
    }
}

pub struct FileStore {
    path: PathBuf,
}

impl FileStore {
    /// Use an absolute path under a trusted, owner-only local directory.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Atomically create the first record without replacing an existing one.
    pub fn provision(&mut self, placement: FirstPlacement) -> Result<(), RecordError> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists).into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let bytes = placement.initial_record().encode()?;
        // The receipt commits the exact current record before that record
        // can become authority. A crash between writes requires reconciliation.
        self.write(&self.receipt(), &Sha256::digest(&bytes), false)?;
        self.write(&self.path, &bytes, false)
    }

    fn directory(&self) -> Result<&std::path::Path, RecordError> {
        self.path
            .parent()
            .filter(|parent| parent.is_absolute())
            .ok_or(RecordError::Malformed)
    }

    fn receipt(&self) -> PathBuf {
        let mut path = self.path.as_os_str().to_os_string();
        path.push(".placed");
        path.into()
    }

    fn expiry_prefix(&self) -> Result<std::ffi::OsString, RecordError> {
        let mut prefix = self
            .path
            .file_name()
            .ok_or(RecordError::Malformed)?
            .to_os_string();
        prefix.push(".expired-");
        Ok(prefix)
    }

    fn expiry_cursor_path(&self) -> PathBuf {
        let mut path = self.path.as_os_str().to_os_string();
        path.push(".expiry-cursor");
        path.into()
    }

    fn expiry_cursor(&self) -> Result<Option<ProtectedLeaseExpired>, RecordError> {
        match Self::read_expiry(&self.expiry_cursor_path()) {
            Ok(expiry) => Ok(Some(expiry)),
            Err(RecordError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn expiry_files(
        &self,
    ) -> Result<impl Iterator<Item = Result<PathBuf, RecordError>>, RecordError> {
        let prefix = self.expiry_prefix()?;
        Ok(self
            .directory()?
            .read_dir()?
            .filter_map(move |entry| match entry {
                Ok(entry) => entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(prefix.as_encoded_bytes())
                    .then(|| Ok(entry.path())),
                Err(error) => Some(Err(error.into())),
            }))
    }

    fn read_expiry(path: &std::path::Path) -> Result<ProtectedLeaseExpired, RecordError> {
        let mut bytes = Vec::new();
        File::open(path)?.take(1025).read_to_end(&mut bytes)?;
        serde_json::from_slice(&bytes).map_err(|_| RecordError::Malformed)
    }

    fn write(&self, path: &std::path::Path, data: &[u8], replace: bool) -> Result<(), RecordError> {
        let directory = self.directory()?;
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        staged.write_all(data)?;
        staged.as_file().sync_all()?;
        if replace {
            staged.persist(path).map_err(|error| error.error)?;
        } else {
            staged
                .persist_noclobber(path)
                .map_err(|error| error.error)?;
        }
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

impl FileStore {
    fn read(&self) -> Result<Vec<u8>, RecordError> {
        let mut bytes = Vec::new();
        File::open(&self.path)?
            .take((MAX_SIZE + 1) as u64)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

impl FileStore {
    fn read_committed(&self) -> Result<(Record, [u8; DIGEST_SIZE]), RecordError> {
        let mut bytes = Vec::new();
        File::open(&self.path)?
            .take((MAX_SIZE + 1) as u64)
            .read_to_end(&mut bytes)?;
        let mut record = Record::decode(&bytes)?;
        let digest: [u8; DIGEST_SIZE] = Sha256::digest(&bytes).into();
        let mut receipt = Vec::new();
        File::open(self.receipt())?
            .take((MAX_SIZE + 1) as u64)
            .read_to_end(&mut receipt)?;
        if receipt != digest {
            let transition = TransitionReceipt::decode(&receipt)?;
            let floor = Floor::from(&record);
            if digest == transition.previous
                && digest != transition.next
                && floor.permits(transition.floor)
            {
                transition.floor.recover(&mut record);
            } else if digest != transition.next || floor != transition.floor {
                return Err(RecordError::ReceiptMismatch);
            }
        }
        Ok((record, digest))
    }
}

impl Store for FileStore {
    fn containment(&self) -> Result<Containment, RecordError> {
        Record::containment(&self.read()?)
    }

    fn load(&self) -> Result<Record, RecordError> {
        self.read_committed().map(|(record, _)| record)
    }

    fn save(&mut self, record: &Record) -> Result<(), RecordError> {
        self.save_with(record, |path, data| self.write(path, data, true))
    }

    fn save_expiry(&mut self, expiry: ProtectedLeaseExpired) -> Result<(), RecordError> {
        if self
            .expiry_cursor()?
            .is_some_and(|cursor| expiry_order(expiry) <= expiry_order(cursor))
        {
            return Ok(());
        }
        let mut name = self.expiry_prefix()?;
        name.push(expiry.execution.to_string());
        let directory = self.directory()?;
        let path = directory.join(name);
        let bytes = serde_json::to_vec(&expiry).map_err(|_| RecordError::Malformed)?;
        match self.write(&path, &bytes, false) {
            Err(RecordError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                if Self::read_expiry(&path)? != expiry {
                    return Err(RecordError::ReceiptMismatch);
                }
                // A previous attempt may have made the name visible before
                // failing its directory sync.
                File::open(directory)?.sync_all()?;
                Ok(())
            }
            result => result,
        }
    }

    fn load_expiries(&self) -> Result<Vec<ProtectedLeaseExpired>, RecordError> {
        let cursor = self.expiry_cursor()?.map(expiry_order);
        let mut evidence = Vec::with_capacity(EXPIRY_BATCH);
        for path in self.expiry_files()? {
            let expiry = Self::read_expiry(&path?)?;
            let key = expiry_order(expiry);
            if cursor.is_none_or(|cursor| key > cursor) {
                let position = evidence.partition_point(|entry| expiry_order(*entry) < key);
                if position < EXPIRY_BATCH {
                    if evidence.len() == EXPIRY_BATCH {
                        evidence.pop();
                    }
                    evidence.insert(position, expiry);
                }
            }
        }
        if !evidence.is_empty() {
            File::open(self.directory()?)?.sync_all()?;
        }
        Ok(evidence)
    }

    fn acknowledge_expiries(&mut self, through: ProtectedLeaseExpired) -> Result<(), RecordError> {
        let cutoff = expiry_order(through);
        if self
            .expiry_cursor()?
            .is_none_or(|cursor| expiry_order(cursor) < cutoff)
        {
            if !self.load_expiries()?.contains(&through) {
                return Err(RecordError::ReceiptMismatch);
            }
            let bytes = serde_json::to_vec(&through).map_err(|_| RecordError::Malformed)?;
            // Return paths interrupted during compaction to this durable cursor.
            self.write(&self.expiry_cursor_path(), &bytes, true)?;
        }
        for path in self.expiry_files()? {
            let path = path?;
            if expiry_order(Self::read_expiry(&path)?) <= cutoff {
                std::fs::remove_file(path)?;
            }
        }
        File::open(self.directory()?)?.sync_all()?;
        Ok(())
    }
}

impl FileStore {
    fn save_with(
        &self,
        record: &Record,
        mut publish: impl FnMut(&std::path::Path, &[u8]) -> Result<(), RecordError>,
    ) -> Result<(), RecordError> {
        let (previous, previous_digest) = self.read_committed()?;
        if record.target != previous.target
            || record.supervisor_token != previous.supervisor_token
            || !Floor::from(&previous).permits(Floor::from(record))
        {
            return Err(RecordError::ReceiptMismatch);
        }
        let bytes = record.encode()?;
        let next_digest: [u8; DIGEST_SIZE] = Sha256::digest(&bytes).into();
        let transition = TransitionReceipt {
            previous: previous_digest,
            next: next_digest,
            floor: Floor::from(record),
        };
        let receipt = self.receipt();
        publish(&receipt, &transition.encode()?)?;
        publish(&self.path, &bytes)?;
        // The caller can change driver state only after this durable
        // narrowing. A completed save therefore cannot be rolled back by
        // restoring its predecessor alone.
        publish(&receipt, &next_digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClockOrigin, Config, Event, Instant, Machine, Outcome, Timing, TimingLimits};
    use uuid::Uuid;

    #[test]
    fn renewal_crash_cuts_fail_closed_and_the_term_floor_never_falls() {
        let target = Target {
            installation: Uuid::from_u128(1),
            host: Uuid::from_u128(2),
            workload: Uuid::from_u128(3),
        };
        let placement = Placement {
            epoch: 2,
            incarnation: 2,
            generation: 2,
        };
        let config = Config {
            target,
            boot: Uuid::from_u128(4),
            protected: true,
            has_other_node: true,
            timing: Timing::new(TimingLimits {
                fast_rate_ppm: 1_000_000,
                max_duration_ns: 20,
                initiation_real_ns: 2,
                completion_host_ns: 2,
                lost_host_ns: 0,
                timer_quantum_ns: 1,
            })
            .unwrap(),
        };
        let policy = RenewalPolicy {
            roster: crate::renewal::LogId {
                term: 1,
                index: 1,
                leader: Uuid::from_u128(5),
            },
            duration: crate::renewal::LeaseDuration(10),
            voter_keys_digest: [1; 32],
        };
        // A save publishes the receipt digest, then the record.
        for (write, cut) in (0..3).flat_map(|write| (0..4).map(move |cut| (write, cut))) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("authority");
            let mut store = FileStore::new(path.clone());
            store
                .provision(FirstPlacement::from_verified_new_placement(
                    AppliedPlacement { target, placement },
                    SupervisorToken::issue(),
                ))
                .unwrap();
            let mut previous = store.load().unwrap();
            previous.process_counter = 1;
            previous.renewal_term = 2;
            previous.renewal_policy = Some(policy);
            previous.request = Some(Request {
                origin: ClockOrigin {
                    boot: config.boot,
                    supervisor: 1,
                },
                challenge: 1,
                sent: Instant(1),
            });
            previous.duration_ns = 10;
            previous.deadline = config.timing.deadline(Instant(1), 10);
            store.save(&previous).unwrap();
            let old_bytes = std::fs::read(&path).unwrap();

            // Within the epoch the term, disablement and pin cannot roll back.
            let mut lower = previous.clone();
            lower.renewal_term = 1;
            assert!(matches!(
                store.save(&lower),
                Err(RecordError::ReceiptMismatch)
            ));
            let mut repinned = previous.clone();
            repinned.renewal_policy = Some(RenewalPolicy {
                voter_keys_digest: [2; 32],
                ..policy
            });
            assert!(matches!(
                store.save(&repinned),
                Err(RecordError::ReceiptMismatch)
            ));
            let mut disabled = previous.clone();
            disabled.renewal_disabled = true;
            store.save(&disabled).unwrap();
            assert!(matches!(
                store.save(&previous),
                Err(RecordError::ReceiptMismatch)
            ));
            let previous = store.load().unwrap();
            assert!(previous.renewal_disabled);

            let mut next = previous.clone();
            next.renewal_term = 9;
            next.request = previous.request.map(|old| Request {
                challenge: 2,
                sent: Instant(4),
                ..old
            });
            next.deadline = config.timing.deadline(Instant(4), 10);

            let mut index = 0;
            let result = store.save_with(&next, |name, bytes| {
                if index < write {
                    index += 1;
                    return store.write(name, bytes, true);
                }
                let mut temp = tempfile::NamedTempFile::new_in(dir.path())?;
                temp.write_all(bytes)?;
                if cut >= 1 {
                    temp.as_file().sync_all()?;
                }
                if cut >= 2 {
                    temp.persist(name).map_err(|error| error.error)?;
                }
                if cut == 3 {
                    File::open(dir.path())?.sync_all()?;
                }
                Err(io::Error::from(io::ErrorKind::Interrupted).into())
            });
            assert!(result.is_err());
            // An unsynced rename can also be lost, represented by cut 1.
            let publications = write + usize::from(cut >= 2);
            let recovered = store.load().unwrap();
            assert!(recovered.renewal_disabled);
            assert_eq!(
                recovered.renewal_term,
                if publications == 0 { 2 } else { 9 }
            );
            if publications == 1 {
                assert_eq!(recovered.deadline, None);
                assert_eq!(recovered.request, None);
                assert_eq!(recovered.outstanding, None);
            } else {
                assert_eq!(
                    &recovered,
                    if publications == 0 { &previous } else { &next }
                );
            }
            let mut machine = Machine::recover(config, Instant(5), Some(&recovered));
            machine.startup_committed();
            assert_eq!(
                machine.step(Instant(5), Event::Start).outcome,
                Some(Outcome::StartRefused)
            );
            // Restoring the older record alone never lowers the floor.
            std::fs::write(&path, &old_bytes).unwrap();
            assert!(matches!(store.load(), Err(RecordError::ReceiptMismatch)));
        }
    }

    #[test]
    fn expiry_files_survive_boot_changes_and_deduplicate_by_execution() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority");
        let mut store = FileStore::new(path.clone());
        let previous = ProtectedLeaseExpired {
            execution: Uuid::from_u128(1),
            origin: ClockOrigin {
                boot: Uuid::from_u128(2),
                supervisor: 3,
            },
            due: Instant(40),
        };
        let current = ProtectedLeaseExpired {
            execution: Uuid::from_u128(4),
            origin: ClockOrigin {
                boot: Uuid::from_u128(5),
                supervisor: 6,
            },
            due: Instant(4),
        };
        store.save_expiry(previous).unwrap();
        store.save_expiry(current).unwrap();
        store.save_expiry(previous).unwrap();
        assert_eq!(
            FileStore::new(path).load_expiries().unwrap(),
            [previous, current]
        );
    }

    #[test]
    fn expiry_acknowledgement_bounds_reads_and_survives_interrupted_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority");
        let mut store = FileStore::new(path.clone());
        let evidence: Vec<_> = (0..EXPIRY_BATCH + 2)
            .map(|index| ProtectedLeaseExpired {
                execution: Uuid::from_u128(index as u128 + 1),
                origin: ClockOrigin {
                    boot: Uuid::from_u128(2),
                    supervisor: 3,
                },
                due: Instant(index as u64 + 1),
            })
            .collect();
        for &expiry in evidence.iter().rev() {
            store.save_expiry(expiry).unwrap();
        }
        assert_eq!(store.load_expiries().unwrap(), evidence[..EXPIRY_BATCH]);
        assert!(store.acknowledge_expiries(evidence[EXPIRY_BATCH]).is_err());
        let last = evidence[EXPIRY_BATCH - 1];
        let old_sidecar = dir
            .path()
            .join(format!("authority.expired-{}", last.execution));
        let bytes = std::fs::read(&old_sidecar).unwrap();
        store.acknowledge_expiries(last).unwrap();
        assert!(!old_sidecar.exists());

        // A crash after the cursor sync but before this unlink leaves this file.
        std::fs::write(&old_sidecar, bytes).unwrap();
        let mut reopened = FileStore::new(path);
        assert_eq!(reopened.load_expiries().unwrap(), evidence[EXPIRY_BATCH..]);
        reopened.acknowledge_expiries(last).unwrap();
        reopened.save_expiry(last).unwrap();
        assert!(!old_sidecar.exists());
        assert_eq!(reopened.load_expiries().unwrap(), evidence[EXPIRY_BATCH..]);
    }
    #[test]
    fn renewal_crash_cuts_keep_the_term_floor_without_restoring_an_arm() {
        let target = Target {
            installation: Uuid::from_u128(1),
            host: Uuid::from_u128(2),
            workload: Uuid::from_u128(3),
        };
        let placement = Placement {
            epoch: 2,
            incarnation: 2,
            generation: 2,
        };
        let config = Config {
            target,
            boot: Uuid::from_u128(4),
            protected: true,
            has_other_node: true,
            timing: Timing::new(TimingLimits {
                fast_rate_ppm: 1_000_000,
                max_duration_ns: 20,
                initiation_real_ns: 2,
                completion_host_ns: 2,
                lost_host_ns: 0,
                timer_quantum_ns: 1,
            })
            .unwrap(),
        };
        for (write, cut) in (0..3).flat_map(|write| (0..4).map(move |cut| (write, cut))) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("authority");
            let mut store = FileStore::new(path.clone());
            store
                .provision(FirstPlacement::from_verified_new_placement(
                    AppliedPlacement { target, placement },
                    SupervisorToken::issue(),
                ))
                .unwrap();
            let mut previous = store.load().unwrap();
            previous.process_counter = 1;
            previous.renewal_term = 2;
            previous.request = Some(Request {
                origin: ClockOrigin {
                    boot: config.boot,
                    supervisor: 1,
                },
                challenge: 1,
                sent: Instant(1),
            });
            previous.duration_ns = 10;
            previous.deadline = config.timing.deadline(Instant(1), 10);
            store.save(&previous).unwrap();
            let old_bytes = std::fs::read(&path).unwrap();
            let mut next = previous.clone();
            next.renewal_term = 9;
            next.request = previous.request.map(|old| Request {
                challenge: 2,
                sent: Instant(4),
                ..old
            });
            next.deadline = config.timing.deadline(Instant(4), 10);

            let mut index = 0;
            let result = store.save_with(&next, |name, bytes| {
                if index < write {
                    index += 1;
                    return store.write(name, bytes, true);
                }
                let mut temp = tempfile::NamedTempFile::new_in(dir.path())?;
                temp.write_all(bytes)?;
                if cut >= 1 {
                    temp.as_file().sync_all()?;
                }
                if cut >= 2 {
                    temp.persist(name).map_err(|error| error.error)?;
                }
                if cut == 3 {
                    File::open(dir.path())?.sync_all()?;
                }
                Err(io::Error::from(io::ErrorKind::Interrupted).into())
            });
            assert!(result.is_err());
            // An unsynced rename can also be lost, represented by cut 1.
            let publications = write + usize::from(cut >= 2);
            let recovered = store.load().unwrap();
            assert_eq!(
                recovered.renewal_term,
                if publications == 0 { 2 } else { 9 }
            );
            assert_eq!(
                recovered.deadline,
                match publications {
                    0 => previous.deadline,
                    1 => None,
                    _ => next.deadline,
                }
            );
            let mut machine = Machine::recover(config, Instant(5), Some(&recovered));
            machine.startup_committed();
            assert_eq!(
                machine.step(Instant(5), Event::Start).outcome,
                Some(Outcome::StartRefused)
            );
            std::fs::write(&path, old_bytes).unwrap();
            if publications == 3 {
                assert!(matches!(store.load(), Err(RecordError::ReceiptMismatch)));
            } else {
                assert_eq!(store.load().unwrap().renewal_term, recovered.renewal_term);
            }
        }
    }
}
