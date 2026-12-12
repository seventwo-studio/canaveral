use crate::{NodeActor, Object, PermanentSpec, PermanentWork, Version};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A control node's suspend-counting boot clock. Only comparable within one boot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlacementTime {
    pub boot: Uuid,
    pub elapsed_nanos: u64,
}

impl PlacementTime {
    pub(crate) fn elapsed_since(self, before: Self) -> Option<u64> {
        (self.boot == before.boot && !self.boot.is_nil())
            .then(|| self.elapsed_nanos.checked_sub(before.elapsed_nanos))
            .flatten()
    }
}

/// Immutable image metadata carried from the project registry resolver to the
/// executor. These fields contain neither registry credentials nor image bytes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryImageDescriptor {
    pub name: RegistryRepository,
    pub root: RegistryBlob,
    pub manifest: RegistryBlob,
    pub platform: RegistryPlatform,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryRepository {
    pub registry: String,
    pub repository: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistryBlob {
    pub digest: String,
    pub size: u64,
    pub media_type: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegistryPlatform {
    Amd64,
    Arm64,
}

impl RegistryPlatform {
    pub(crate) fn architecture(self) -> &'static str {
        match self {
            Self::Amd64 => "x86_64",
            Self::Arm64 => "aarch64",
        }
    }
}

impl RegistryImageDescriptor {
    pub(crate) fn valid(&self, architecture: &str) -> bool {
        let name = &self.name;
        let clean = |value: &str, extra: &[u8]| {
            !value.is_empty()
                && value.len() <= 255
                && value.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || extra.contains(&byte)
                })
        };
        let manifest_type = |media: &str| {
            matches!(
                media,
                "application/vnd.oci.image.manifest.v1+json"
                    | "application/vnd.docker.distribution.manifest.v2+json"
            )
        };
        let blob = |value: &RegistryBlob| {
            (1..=2 * 1024 * 1024).contains(&value.size)
                && value.digest.strip_prefix("sha256:").is_some_and(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
                })
        };
        self.platform.architecture() == architecture
            && clean(&name.registry, b".-:")
            && clean(&name.repository, b"/._-")
            && blob(&self.root)
            && blob(&self.manifest)
            && manifest_type(&self.manifest.media_type)
            && (self.root == self.manifest
                || matches!(
                    self.root.media_type.as_str(),
                    "application/vnd.oci.image.index.v1+json"
                        | "application/vnd.docker.distribution.manifest.list.v2+json"
                ))
    }
}

pub type ServiceImages = BTreeMap<Uuid, RegistryImageDescriptor>;

/// Digest of everything a container host launches from at one generation:
/// the committed spec, including each container's command and arguments,
/// and the pinned images. A count-only replica change keeps the generation,
/// so the replica count is excluded.
pub fn container_launch_digest(spec: &PermanentSpec, images: &ServiceImages) -> crate::Fingerprint {
    // All fields are infallibly JSON serializable with string map keys.
    let bytes = serde_json::to_vec(&("container-launch-v1", spec.with_replica_count(0), images))
        .expect("launch identity");
    crate::Fingerprint::of(&bytes)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinnedServiceImages {
    pub generation: Version,
    pub images: ServiceImages,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteRefusal {
    NoExecutor,
    ExecutorRefused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteResult {
    Accepted,
    Started,
    Probe {
        sample: crate::ServiceProbeReport,
    },
    Exited {
        container: u16,
        exit_status: u32,
    },
    Refused {
        reason: RemoteRefusal,
    },
    /// Stop, destroy and detach of this exact execution were each proven
    /// after it may have started, without a natural exit.
    Absent,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProgress {
    pub work: PermanentWork,
    pub sequence: Version,
    pub result: RemoteResult,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDispatch {
    pub work: PermanentWork,
    pub assignment_id: Uuid,
    pub spec: PermanentSpec,
    pub images: ServiceImages,
    pub progress: Option<RemoteProgress>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemotePlacement {
    AttestMesh {
        node: NodeActor,
        identity_revision: Version,
        expires_at: u64,
        observed: PlacementTime,
    },
    ResolveImages {
        object: Object,
        generation: Version,
        images: Option<ServiceImages>,
    },
    Reserve {
        object: Object,
        replica: u16,
        generation: Version,
        node: NodeActor,
        ledger_revision: Version,
    },
    Offer {
        object: Object,
        replica: u16,
        generation: Version,
        node: NodeActor,
    },
    Report {
        progress: RemoteProgress,
        enrolment_key: String,
    },
    /// Release a cleaned remote replica's reservation: an older generation's,
    /// or one the restart policy leaves unused at this generation. For the highest
    /// retiring slot, finish scale-down once it is unbound. For a deleting
    /// service, the last desired slot then confirms removal.
    Release { object: Object, replica: u16 },
    /// Acknowledge installation of the local routing and containment policy.
    ActivateNetwork {
        project: crate::ProjectScope,
        node: NodeActor,
        generation: Version,
        range_base: std::net::Ipv4Addr,
        range_prefix: u8,
    },
    /// Acknowledge cleanup of a retired address in a still-owned slice.
    ReleaseNetworkAddress {
        project: crate::ProjectScope,
        node: NodeActor,
        generation: Version,
        retirement: Version,
    },
    /// Acknowledge read-back of removal on the exact empty host slice.
    ReleaseNetwork {
        project: crate::ProjectScope,
        node: NodeActor,
        generation: Version,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshPlacementAdmission {
    pub node: NodeActor,
    pub controller: NodeActor,
    pub observed: PlacementTime,
    pub identity_revision: Version,
    pub expires_at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = r#"{"schemaVersion":1,"name":"fixture","workload":{"kind":"service","config":{"architecture":"aarch64","containers":[{"name":"web","image":{"id":"00000000-0000-0000-0000-0000000003de"},"resources":{"cpuMillicores":16,"memoryBytes":0,"diskBytes":0,"gpuMemoryBytes":0},"ports":[],"healthCheck":null,"restartPolicy":"on_failure","volumes":[],"secrets":[],"command":["/bin/wget"],"args":["-q","-O-"]},{"name":"worker","image":{"id":"00000000-0000-0000-0000-0000000003de"},"resources":{"cpuMillicores":16,"memoryBytes":0,"diskBytes":0,"gpuMemoryBytes":0},"ports":[],"healthCheck":null,"restartPolicy":"on_failure","volumes":[],"secrets":[]}],"replicas":2}}}"#;
    const IMAGES: &str = r#"{"00000000-0000-0000-0000-0000000003de":{"name":{"registry":"registry.example","repository":"fixture/hello"},"root":{"digest":"sha256:a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1","size":642,"mediaType":"application/vnd.oci.image.manifest.v1+json"},"manifest":{"digest":"sha256:a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1","size":642,"mediaType":"application/vnd.oci.image.manifest.v1+json"},"platform":"arm64"}}"#;

    /// The launch digest is committed in container admissions, so any change
    /// to its serialisation changes replicated content and must be caught.
    #[test]
    fn container_launch_digest_golden() {
        let spec: PermanentSpec = serde_json::from_str(SPEC).unwrap();
        let images: ServiceImages = serde_json::from_str(IMAGES).unwrap();
        assert_eq!(serde_json::to_string(&spec).unwrap(), SPEC);
        assert_eq!(serde_json::to_string(&images).unwrap(), IMAGES);
        let hex: String = container_launch_digest(&spec, &images)
            .bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            hex,
            "bd3f5dd25ded25c6e76c521d099c911ad0a30a231d4953e7ce4ee8e91f03f118"
        );
    }
}
