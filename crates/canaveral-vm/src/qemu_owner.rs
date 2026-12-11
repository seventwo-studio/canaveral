use crate::{InstanceHandle, VmSpec};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Deserialize, Serialize)]
pub(crate) struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) firecracker: Option<crate::firecracker::Runtime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) supervisor_verifier: Option<[u8; 32]>,
    pub(crate) handle: InstanceHandle,
    pub(crate) spec: VmSpec,
    pub(crate) firmware_code: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_stamp: Option<BaseStamp>,
    /// Identity of the instance directory the Firecracker driver created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) directory: Option<OwnedDirectory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) windows: Option<WindowsOwner>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct BaseStamp {
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) size: u64,
    pub(crate) modified: (i64, i64),
    pub(crate) changed: (i64, i64),
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct WindowsOwner {
    pub(crate) immutable: Vec<(String, BaseStamp)>,
    pub(crate) variables: OwnedPath,
    pub(crate) tpm: OwnedPath,
    /// Identity of the instance directory this driver created. Recovery
    /// removes a directory only while it still matches.
    pub(crate) directory: OwnedDirectory,
    pub(crate) tpm_state: TpmState,
    pub(crate) completed_install: Option<uuid::Uuid>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(crate) struct OwnedPath {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(crate) struct OwnedDirectory {
    pub(crate) path: OwnedPath,
    pub(crate) marker: uuid::Uuid,
}

/// Persistent vTPM state. Only `Fresh` permits creating a TPM, and only
/// before any guest has executed with it.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TpmState {
    Fresh,
    /// A generation's swtpm may be writing the state. `initialised` records
    /// that permanent state exists and a guest may have used it.
    InUse {
        generation: uuid::Uuid,
        initialised: bool,
    },
    /// Permanent state after its writer stopped, identified by its digest.
    Sealed {
        generation: uuid::Uuid,
        sha256: [u8; 32],
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OwnerFile;

    #[test]
    fn firecracker_record_preserves_protected_runtime() {
        let bytes = include_str!("../tests/qemu-owner-protected-v1.json");
        let mut value: serde_json::Value = serde_json::from_str(bytes).unwrap();
        let runtime = serde_json::json!({
            "engine_directory": "/verified-engines/v1.18.0/x86_64",
            "uid": 47001,
            "gid": 47001,
        });
        value["protected_owner_v1"]["firecracker"] = runtime.clone();
        let parsed: OwnerFile<Record> = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), value);
        let owner = parsed
            .into_record(|record| record.supervisor_verifier.is_some())
            .unwrap();
        assert_eq!(
            serde_json::to_value(owner.firecracker.unwrap()).unwrap(),
            runtime
        );
    }

    #[test]
    fn qemu_owner_record_roundtrips_with_legacy_compatibility() {
        crate::testing::assert_owner_golden::<Record>("qemu", |record| {
            record.supervisor_verifier.is_some()
        });
        let bytes = include_str!("../tests/qemu-owner-protected-v1.json")
            .trim_end()
            .as_bytes();
        let value: OwnerFile<Record> = serde_json::from_slice(bytes).unwrap();
        assert_eq!(serde_json::to_vec(&value).unwrap(), bytes);

        let mut explicit_null: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        explicit_null["protected_owner_v1"]["base_stamp"] = serde_json::Value::Null;
        let value: OwnerFile<Record> = serde_json::from_value(explicit_null).unwrap();
        assert_eq!(serde_json::to_vec(&value).unwrap(), bytes);

        let value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        let mut legacy = value["protected_owner_v1"].clone();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("supervisor_verifier");
        let mut legacy_null = legacy.clone();
        legacy_null["base_stamp"] = serde_json::Value::Null;
        let value: OwnerFile<Record> = serde_json::from_value(legacy_null).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), legacy);
    }
}
