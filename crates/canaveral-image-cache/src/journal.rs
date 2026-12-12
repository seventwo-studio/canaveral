use crate::disk::Binding;
use crate::{Digest, Error, Exposure, ImageId, OperationId, Revision};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const MAGIC: &[u8] = b"CNVIMG02";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Request {
    Fetch(ImageId, Revision),
    Pin(ImageId, Uuid, Exposure),
    Unpin(ImageId, Uuid),
    Collect(ImageId),
}

impl Request {
    pub fn project(&self) -> Uuid {
        match self {
            Self::Fetch(id, _) | Self::Pin(id, ..) | Self::Unpin(id, _) | Self::Collect(id) => {
                id.project
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub id: ImageId,
    pub revision: Revision,
    pub binding: Binding,
    pub pins: BTreeSet<Uuid>,
    pub quarantine: Option<Uuid>,
}

impl Entry {
    pub fn name(&self) -> String {
        self.quarantine.map_or_else(
            || self.id.name(),
            |nonce| format!(".image-quarantine-{nonce}"),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Download {
    pub id: ImageId,
    pub revision: Revision,
    pub stage: Uuid,
    pub operations: BTreeSet<OperationId>,
    pub ready: Option<Binding>,
}

impl Download {
    pub fn request(&self) -> Request {
        Request::Fetch(self.id, self.revision)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Deletion {
    pub id: ImageId,
    pub operation: OperationId,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Journal {
    pub entries: Vec<Entry>,
    pub downloads: Vec<Download>,
    pub deleting: Option<Deletion>,
    pub receipts: BTreeMap<Uuid, BTreeMap<OperationId, Request>>,
    pub retired: BTreeMap<Uuid, u64>,
    pub floors: Option<(u64, Digest)>,
}

impl Journal {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut bytes = MAGIC.to_vec();
        serde_json::to_writer(&mut bytes, self).map_err(|_| Error::Journal)?;
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let journal: Self =
            serde_json::from_slice(bytes.strip_prefix(MAGIC).ok_or(Error::Journal)?)
                .map_err(|_| Error::Journal)?;
        let mut keys = BTreeSet::new();
        let mut downloads = BTreeSet::new();
        if journal.entries.iter().any(|entry| {
            entry.id.project.is_nil()
                || entry.id.digest != entry.revision.digest
                || !keys.insert(entry.id)
        }) || journal.downloads.iter().any(|download| {
            download.id.project.is_nil()
                || download.id.digest != download.revision.digest
                || !downloads.insert(download.id)
                || journal.entries.iter().any(|entry| {
                    entry.id == download.id
                        && (entry.quarantine.is_none()
                            || !entry.pins.is_empty()
                            || entry.revision != download.revision)
                })
        }) || journal.receipts.iter().any(|(project, receipts)| {
            let retired = journal.retired.get(project).copied().unwrap_or(0);
            receipts
                .iter()
                .any(|(op, request)| op.get() <= retired || request.project() != *project)
        }) || journal
            .deleting
            .is_some_and(|deletion| !journal.entries.iter().any(|entry| entry.id == deletion.id))
        {
            return Err(Error::Journal);
        }
        Ok(journal)
    }

    pub fn remember(&mut self, operation: OperationId, request: Request) {
        self.receipts
            .entry(request.project())
            .or_default()
            .insert(operation, request);
    }

    pub fn finish_fetch(&mut self, work: Download, binding: Binding, quarantine: Option<Uuid>) {
        if quarantine.is_none() {
            let request = work.request();
            for op in &work.operations {
                self.remember(*op, request.clone());
            }
        }
        self.entries.retain(|entry| entry.id != work.id);
        self.entries.push(Entry {
            id: work.id,
            revision: work.revision,
            binding,
            pins: BTreeSet::new(),
            quarantine,
        });
    }

    pub fn finish_delete(&mut self, deletion: Deletion) {
        self.entries.retain(|entry| entry.id != deletion.id);
        self.remember(deletion.operation, Request::Collect(deletion.id));
        self.deleting = None;
    }
}
