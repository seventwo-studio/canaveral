use crate::disk::Binding;
use crate::{Digest, Error, Exposure, ImageId, OperationId, Revision};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const MAGIC: &[u8] = b"CNVIMG01";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
pub(crate) struct Entry {
    pub id: ImageId,
    pub revision: Revision,
    pub binding: Binding,
    pub pins: BTreeSet<Uuid>,
    pub quarantined: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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
        if journal
            .entries
            .iter()
            .map(|entry| (entry.id, entry.revision))
            .chain(
                journal
                    .downloads
                    .iter()
                    .map(|download| (download.id, download.revision)),
            )
            .any(|(id, revision)| {
                id.project.is_nil() || id.digest != revision.digest || !keys.insert(id)
            })
            || journal.receipts.iter().any(|(project, receipts)| {
                let retired = journal.retired.get(project).copied().unwrap_or(0);
                receipts
                    .iter()
                    .any(|(op, request)| op.get() <= retired || request.project() != *project)
            })
            || journal.deleting.is_some_and(|deletion| {
                !journal.entries.iter().any(|entry| entry.id == deletion.id)
            })
        {
            return Err(Error::Journal);
        }
        Ok(journal)
    }

    pub fn receipt_cells(&self) -> usize {
        self.retired.len() + self.receipts.values().map(BTreeMap::len).sum::<usize>()
    }

    pub fn remember(&mut self, operation: OperationId, request: Request) {
        self.receipts
            .entry(request.project())
            .or_default()
            .insert(operation, request);
    }

    pub fn finish_fetch(&mut self, work: Download, binding: Binding, quarantined: bool) {
        if !quarantined {
            let request = work.request();
            for op in &work.operations {
                self.remember(*op, request.clone());
            }
        }
        self.entries.push(Entry {
            id: work.id,
            revision: work.revision,
            binding,
            pins: BTreeSet::new(),
            quarantined,
        });
    }

    pub fn finish_delete(&mut self, deletion: Deletion) {
        self.entries.retain(|entry| entry.id != deletion.id);
        self.remember(deletion.operation, Request::Collect(deletion.id));
        self.deleting = None;
    }
}
