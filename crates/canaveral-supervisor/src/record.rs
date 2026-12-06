use crate::renewal::{Journal, RenewalPolicy};
use crate::{
    AppliedPlacement, Deadline, Placement, ProtectedLeaseExpired, Report, Request, Target,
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
const VERSION: u8 = 3;
const LEGACY_VERSION: u8 = 2;
const HEADER: usize = MAGIC.len() + 1 + 32;
const MAX_SIZE: usize = 32768;
const DIGEST_SIZE: usize = 32;
const TRANSITION_MAGIC: &[u8; 4] = b"CNVT";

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_expiry: Option<ProtectedLeaseExpired>,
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
            last_expiry: record
                .last_report
                .and_then(|report| report.protected_lease_expired),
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
        record.renewal_journal = None;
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

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_token: Option<SupervisorToken>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) renewal_journal: Option<Journal>,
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

impl Record {
    pub fn encode(&self) -> Result<Vec<u8>, RecordError> {
        let payload = serde_json::to_vec(self).map_err(|_| RecordError::Malformed)?;
        let mut bytes = Vec::with_capacity(HEADER + payload.len());
        bytes.extend_from_slice(MAGIC);
        bytes.push(if self.supervisor_token.is_some() {
            VERSION
        } else {
            LEGACY_VERSION
        });
        bytes.extend_from_slice(&Sha256::digest(&payload));
        bytes.extend_from_slice(&payload);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, RecordError> {
        if bytes.len() < HEADER || bytes.len() > MAX_SIZE || !bytes.starts_with(MAGIC) {
            return Err(RecordError::Malformed);
        }
        let version = bytes[MAGIC.len()];
        if !matches!(version, VERSION | LEGACY_VERSION) {
            return Err(RecordError::UnsupportedVersion(version));
        }
        let (header, payload) = bytes.split_at(HEADER);
        if Sha256::digest(payload)[..] != header[MAGIC.len() + 1..] {
            return Err(RecordError::Checksum);
        }
        let record: Self = serde_json::from_slice(payload).map_err(|_| RecordError::Malformed)?;
        if (version == VERSION) != record.supervisor_token.is_some()
            || record
                .last_report
                .is_some_and(|report| report.target != record.target)
            || record.deadline.is_some_and(|deadline| {
                record
                    .request
                    .is_none_or(|request| request.sent != deadline.sent)
                    || deadline.duration_ns != record.duration_ns
            })
        {
            return Err(RecordError::Malformed);
        }
        Ok(record)
    }
}

/// A successful save means the new record is durable, including its name.
/// A single supervisor owns the trusted directory and is the only writer.
pub trait Store {
    fn load(&self) -> Result<Record, RecordError>;
    fn save(&mut self, record: &Record) -> Result<(), RecordError>;
}

/// One-use capability issued by the placement path for a newly placed workload.
/// Recreating it for an existing placement requires operator reprovisioning.
pub struct FirstPlacement(AppliedPlacement, SupervisorToken);

impl FirstPlacement {
    pub fn from_verified_new_placement(
        placement: AppliedPlacement,
        owner: SupervisorToken,
    ) -> Self {
        Self(placement, owner)
    }

    pub fn initial_record(self) -> Record {
        Record {
            supervisor_token: Some(self.1),
            target: self.0.target,
            placement: self.0.placement,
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
            renewal_policy: None,
            renewal_term: 0,
            renewal_journal: None,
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
    fn load(&self) -> Result<Record, RecordError> {
        self.read_committed().map(|(record, _)| record)
    }

    fn save(&mut self, record: &Record) -> Result<(), RecordError> {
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
        self.write(&receipt, &transition.encode()?, true)?;
        self.write(&self.path, &bytes, true)?;
        // The caller can change driver state only after this durable
        // narrowing. A completed save therefore cannot be rolled back by
        // restoring its predecessor alone.
        self.write(&receipt, &next_digest, true)
    }
}
