use crate::{Deadline, Placement, Report, Request, Target};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::PathBuf,
};

const MAGIC: &[u8; 4] = b"CNVS";
const VERSION: u8 = 1;
const HEADER: usize = MAGIC.len() + 1 + 32;
const MAX_SIZE: usize = 8192;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Record {
    pub target: Target,
    pub placement: Placement,
    pub admitted: bool,
    pub required_revocation: u64,
    pub applied_revocation: u64,
    pub caught_up: bool,
    pub request: Request,
    pub duration_ns: u64,
    pub deadline: Option<Deadline>,
    pub last_report: Report,
}

#[derive(Debug)]
pub enum RecordError {
    Io(io::Error),
    Malformed,
    UnsupportedVersion(u8),
    Checksum,
}

impl From<io::Error> for RecordError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl Record {
    pub fn encode(&self) -> Result<Vec<u8>, RecordError> {
        let payload = serde_json::to_vec(self).map_err(|_| RecordError::Malformed)?;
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
        if record.last_report.target != record.target
            || record.deadline.is_some_and(|deadline| {
                deadline.sent != record.request.sent || deadline.duration_ns != record.duration_ns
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
    fn save(&mut self, record: &Record) -> Result<(), RecordError>;
}

pub struct FileStore {
    path: PathBuf,
}

impl FileStore {
    /// Use an absolute path under a trusted, owner-only local directory.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn load(&self) -> Result<Record, RecordError> {
        let mut bytes = Vec::new();
        File::open(&self.path)?
            .take((MAX_SIZE + 1) as u64)
            .read_to_end(&mut bytes)?;
        Record::decode(&bytes)
    }
}

impl Store for FileStore {
    fn save(&mut self, record: &Record) -> Result<(), RecordError> {
        let directory = self
            .path
            .parent()
            .filter(|parent| parent.is_absolute())
            .ok_or(RecordError::Malformed)?;
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        staged.write_all(&record.encode()?)?;
        staged.as_file().sync_all()?;
        staged.persist(&self.path).map_err(|error| error.error)?;
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}
