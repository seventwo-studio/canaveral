use crate::{AppliedPlacement, Deadline, EmergencyStopResult, Placement, Report, Request, Target};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::PathBuf,
};

const MAGIC: &[u8; 4] = b"CNVS";
// Version 4 stores displaced runs as a set and derives execution bounds from halt proof.
const VERSION: u8 = 4;
const HEADER: usize = MAGIC.len() + 1 + 32;
const MAX_SIZE: usize = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Record {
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
        let record: Self = serde_json::from_slice(payload).map_err(|_| RecordError::Malformed)?;
        if !record.valid() {
            return Err(RecordError::Malformed);
        }
        Ok(record)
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

/// A successful save means the new record is durable, including its name.
/// A single supervisor owns the trusted directory and is the only writer.
pub trait Store {
    fn load(&self) -> Result<Record, RecordError>;
    fn save(&mut self, record: &Record) -> Result<(), RecordError>;
}

/// One-use capability issued by the placement path for a newly placed workload.
/// Recreating it for an existing placement requires operator reprovisioning.
pub struct FirstPlacement(AppliedPlacement);

impl FirstPlacement {
    pub fn from_verified_new_placement(placement: AppliedPlacement) -> Self {
        Self(placement)
    }

    pub fn initial_record(self) -> Record {
        Record {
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
}

impl Store for FileStore {
    fn load(&self) -> Result<Record, RecordError> {
        let mut bytes = Vec::new();
        File::open(&self.path)?
            .take((MAX_SIZE + 1) as u64)
            .read_to_end(&mut bytes)?;
        let record = Record::decode(&bytes)?;
        let mut receipt = Vec::new();
        File::open(self.receipt())?
            .take(33)
            .read_to_end(&mut receipt)?;
        if receipt != Sha256::digest(&bytes)[..] {
            return Err(RecordError::ReceiptMismatch);
        }
        Ok(record)
    }

    fn save(&mut self, record: &Record) -> Result<(), RecordError> {
        let previous = self.load()?;
        if record.target != previous.target
            || record.placement.epoch < previous.placement.epoch
            || record.placement.incarnation < previous.placement.incarnation
            || record.placement.generation < previous.placement.generation
            || record.process_counter < previous.process_counter
        {
            return Err(RecordError::ReceiptMismatch);
        }
        let bytes = record.encode()?;
        self.write(&self.receipt(), &Sha256::digest(&bytes), true)?;
        self.write(&self.path, &bytes, true)
    }
}
