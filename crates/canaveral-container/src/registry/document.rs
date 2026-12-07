use super::{digest, valid_digest, ImageProcess, ImageProcessRefusal, PullError, PullLimits};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_INDEX: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
const OCI_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
const OCI_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const DOCKER_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
pub(super) const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Blob {
    pub(super) digest: String,
    pub(super) size: u64,
    pub(super) media_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) data: Option<String>,
}

impl Blob {
    pub(super) fn validate_digest(&self) -> Result<(), PullError> {
        if !self.urls.is_empty() || self.data.is_some() {
            return Err(PullError::InvalidDocument);
        }
        if !valid_digest(&self.digest) {
            return Err(PullError::DigestMismatch);
        }
        Ok(())
    }

    pub(super) fn validate_size(&self, max: u64, limit: PullError) -> Result<(), PullError> {
        self.validate_digest()?;
        if self.size == 0 || self.size > max {
            return Err(limit);
        }
        Ok(())
    }

    pub(super) fn layer(&self) -> Result<Layer, PullError> {
        let gzip = match self.media_type.as_str() {
            OCI_TAR => false,
            OCI_GZIP | DOCKER_GZIP => true,
            _ => return Err(PullError::MediaType),
        };
        Ok(Layer {
            digest: self.digest.clone(),
            size: self.size,
            gzip,
        })
    }
}

pub(crate) struct Layer {
    pub(crate) digest: String,
    pub(crate) size: u64,
    pub(crate) gzip: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Platform {
    Amd64,
    Arm64,
}

impl Platform {
    pub(super) fn native() -> Result<Self, PullError> {
        match std::env::consts::ARCH {
            "x86_64" => Ok(Self::Amd64),
            "aarch64" => Ok(Self::Arm64),
            _ => Err(PullError::Platform),
        }
    }

    pub(super) fn arch(self) -> &'static str {
        match self {
            Self::Amd64 => "amd64",
            Self::Arm64 => "arm64",
        }
    }

    fn accepts(self, os: &str, arch: &str, variant: Option<&str>) -> bool {
        os == "linux"
            && arch == self.arch()
            && matches!(
                (self, variant),
                (_, None | Some("")) | (Self::Arm64, Some("v8"))
            )
    }
}

pub(super) enum Document {
    Index(Index),
    Manifest(Manifest),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wire {
    schema_version: u32,
    media_type: Option<String>,
    artifact_type: Option<String>,
    subject: Option<serde::de::IgnoredAny>,
    manifests: Option<Vec<IndexMember>>,
    config: Option<Blob>,
    layers: Option<Vec<Blob>>,
}

#[derive(Deserialize)]
struct IndexMember {
    #[serde(flatten)]
    blob: Blob,
    platform: Option<IndexPlatform>,
}

#[derive(Deserialize)]
struct IndexPlatform {
    os: String,
    architecture: String,
    variant: Option<String>,
}

pub(super) struct Index(Vec<IndexMember>);

impl Index {
    pub(super) fn select(self, platform: Platform, max: u64) -> Result<Blob, PullError> {
        let mut matches = self.0.into_iter().filter(|member| {
            member
                .platform
                .as_ref()
                .is_some_and(|p| platform.accepts(&p.os, &p.architecture, p.variant.as_deref()))
        });
        let blob = matches.next().ok_or(PullError::Platform)?.blob;
        if matches.next().is_some() {
            return Err(PullError::Platform);
        }
        blob.validate_size(max, PullError::ManifestSize)?;
        if !matches!(blob.media_type.as_str(), OCI_MANIFEST | DOCKER_MANIFEST) {
            return Err(PullError::MediaType);
        }
        Ok(blob)
    }
}

pub(super) struct Manifest {
    pub(super) config: Blob,
    pub(super) layers: Vec<Blob>,
}

impl Manifest {
    pub(super) fn validate(&self, limits: PullLimits) -> Result<u64, PullError> {
        if !(1..=limits.layer_count).contains(&self.layers.len()) {
            return Err(PullError::LayerCount);
        }
        self.config
            .validate_size(limits.config_bytes, PullError::ConfigSize)?;
        if !matches!(self.config.media_type.as_str(), OCI_CONFIG | DOCKER_CONFIG) {
            return Err(PullError::MediaType);
        }
        let mut total = self.config.size;
        for layer in &self.layers {
            layer.validate_size(limits.layer_bytes, PullError::LayerSize)?;
            layer.layer()?;
            total = total.checked_add(layer.size).ok_or(PullError::TotalSize)?;
        }
        if total > limits.total_bytes {
            return Err(PullError::TotalSize);
        }
        Ok(total)
    }
}

impl Document {
    pub(super) fn parse(blob: &Blob, bytes: &[u8]) -> Result<Self, PullError> {
        let view: Value = serde_json::from_slice(bytes).map_err(|_| PullError::InvalidDocument)?;
        check_keys(
            &view,
            &[
                "schemaVersion",
                "mediaType",
                "artifactType",
                "subject",
                "manifests",
                "config",
                "layers",
            ],
        )?;
        for descriptor in view
            .get("config")
            .into_iter()
            .chain(view["layers"].as_array().into_iter().flatten())
            .chain(view["manifests"].as_array().into_iter().flatten())
        {
            check_keys(
                descriptor,
                &["digest", "size", "mediaType", "urls", "data", "platform"],
            )?;
        }
        let wire: Wire = serde_json::from_slice(bytes).map_err(|_| PullError::InvalidDocument)?;
        if wire.schema_version != 2 || wire.artifact_type.is_some() || wire.subject.is_some() {
            return Err(PullError::InvalidDocument);
        }
        if wire
            .media_type
            .is_some_and(|media_type| media_type != blob.media_type)
        {
            return Err(PullError::MediaType);
        }
        match (
            blob.media_type.as_str(),
            wire.manifests,
            wire.config,
            wire.layers,
        ) {
            (OCI_INDEX | DOCKER_INDEX, Some(members), None, None) => {
                Ok(Self::Index(Index(members)))
            }
            (OCI_MANIFEST | DOCKER_MANIFEST, None, Some(config), Some(layers)) => {
                Ok(Self::Manifest(Manifest { config, layers }))
            }
            _ => Err(PullError::InvalidDocument),
        }
    }

    pub(super) fn manifest(self) -> Result<Manifest, PullError> {
        let Self::Manifest(manifest) = self else {
            return Err(PullError::InvalidDocument);
        };
        Ok(manifest)
    }
}

pub(super) fn manifest_type(value: &str) -> bool {
    matches!(
        value,
        OCI_INDEX | DOCKER_INDEX | OCI_MANIFEST | DOCKER_MANIFEST
    )
}

#[derive(Deserialize)]
pub(super) struct ImageConfiguration {
    os: String,
    architecture: String,
    variant: Option<String>,
    pub(super) rootfs: RootFs,
}

#[derive(Deserialize)]
pub(super) struct RootFs {
    #[serde(rename = "type")]
    kind: String,
    pub(super) diff_ids: Vec<String>,
}

impl ImageConfiguration {
    pub(super) fn parse(
        bytes: &[u8],
        platform: Platform,
        layers: usize,
    ) -> Result<Self, PullError> {
        let view: Value = serde_json::from_slice(bytes).map_err(|_| PullError::InvalidDocument)?;
        check_keys(&view, &["os", "architecture", "variant", "rootfs"])?;
        check_keys(&view["rootfs"], &["type", "diff_ids"])?;
        let config: Self = serde_json::from_slice(bytes).map_err(|_| PullError::InvalidDocument)?;
        if !platform.accepts(&config.os, &config.architecture, config.variant.as_deref()) {
            return Err(PullError::Platform);
        }
        if config.rootfs.kind != "layers" || layers == 0 || config.rootfs.diff_ids.len() != layers {
            return Err(PullError::InvalidDocument);
        }
        if !config.rootfs.diff_ids.iter().all(|id| valid_digest(id)) {
            return Err(PullError::DigestMismatch);
        }
        Ok(config)
    }

    pub(super) fn chain(&self) -> Result<String, PullError> {
        let mut ids = self.rootfs.diff_ids.iter();
        let mut chain = ids.next().ok_or(PullError::InvalidDocument)?.clone();
        for layer in ids {
            let mut hash = Sha256::new();
            hash.update(chain.as_bytes());
            hash.update(b" ");
            hash.update(layer.as_bytes());
            chain = format!("sha256:{:x}", hash.finalize());
        }
        Ok(chain)
    }
}

/// This projection controls only the process defaults and environment. The caller still
/// supplies the sandbox policy, including user, mounts and readiness probes.
pub(super) fn image_process(bytes: &[u8]) -> Result<ImageProcess, ImageProcessRefusal> {
    use ImageProcessRefusal as Refusal;

    #[derive(Deserialize)]
    struct Config {
        os: String,
        config: Process,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Process {
        entrypoint: Option<Vec<String>>,
        cmd: Option<Vec<String>>,
        env: Option<Vec<String>>,
        working_dir: Option<String>,
        // A Docker compatibility field for Windows command lines. Linux
        // executes the stored argument vector regardless of the marker.
        #[serde(rename = "ArgsEscaped")]
        _args_escaped: Option<bool>,
        volumes: Option<std::collections::BTreeMap<String, Value>>,
        #[serde(rename = "Healthcheck")]
        healthcheck: Option<DockerHealthcheck>,
    }

    #[derive(Deserialize)]
    struct DockerHealthcheck {
        #[serde(rename = "Test")]
        test: Option<Vec<String>>,
    }

    let view: Value = serde_json::from_slice(bytes).map_err(|_| Refusal::Config)?;
    check_keys(&view, &["os", "config"]).map_err(|_| Refusal::Config)?;
    check_keys(
        &view["config"],
        &[
            "Entrypoint",
            "Cmd",
            "Env",
            "WorkingDir",
            "ArgsEscaped",
            "Volumes",
            "Healthcheck",
        ],
    )
    .map_err(|_| Refusal::Config)?;
    if let Some(healthcheck) = view["config"]
        .get("Healthcheck")
        .filter(|field| !field.is_null())
    {
        check_keys(healthcheck, &["Test"]).map_err(|_| Refusal::Healthcheck)?;
    }
    let Config { os, config } = serde_json::from_slice(bytes).map_err(|_| Refusal::Config)?;
    if os != "linux" {
        return Err(Refusal::Platform);
    }
    if !matches!(config.working_dir.as_deref(), None | Some("" | "/")) {
        return Err(Refusal::WorkingDirectory);
    }
    if config.volumes.is_some_and(|volumes| !volumes.is_empty()) {
        return Err(Refusal::Volumes);
    }
    if config
        .healthcheck
        .and_then(|check| check.test)
        .is_some_and(|test| !test.is_empty() && test != ["NONE"])
    {
        return Err(Refusal::Healthcheck);
    }
    let entrypoint = config.entrypoint.unwrap_or_default();
    let cmd = config.cmd.unwrap_or_default();
    if !canaveral_domain::process_items_valid(&entrypoint)
        || !canaveral_domain::process_items_valid(&cmd)
    {
        return Err(Refusal::Command);
    }
    let mut environment = std::collections::BTreeMap::new();
    for pair in config.env.unwrap_or_default() {
        let (key, value) = pair.split_once('=').ok_or(Refusal::Environment)?;
        if environment
            .insert(key.to_owned(), value.to_owned())
            .is_some()
        {
            return Err(Refusal::Environment);
        }
    }
    crate::spec::environment_valid(&environment)
        .then_some(ImageProcess {
            entrypoint,
            cmd,
            environment,
        })
        .ok_or(Refusal::Environment)
}

pub(super) fn check_digest(bytes: &[u8], expected: &str) -> Result<(), PullError> {
    if digest(bytes) != expected {
        return Err(PullError::DigestMismatch);
    }
    Ok(())
}

// Go's JSON decoder also accepts case-folded names. The verified manifest
// and config will be decoded again in containerd, so refuse aliases that
// could make it read a different descriptor or uncompressed digest list.
fn check_keys(value: &Value, fields: &[&str]) -> Result<(), PullError> {
    let attributes = value.as_object().ok_or(PullError::InvalidDocument)?;
    if attributes.keys().any(|key| {
        !key.is_ascii()
            || fields
                .iter()
                .any(|field| key != *field && key.eq_ignore_ascii_case(field))
    }) {
        return Err(PullError::InvalidDocument);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_docker_layer_type_with_unspecified_compression() {
        let blob = Blob {
            digest: format!("sha256:{}", "a".repeat(64)),
            size: 1024,
            media_type: "application/vnd.docker.image.rootfs.diff.tar".into(),
            urls: Vec::new(),
            data: None,
        };
        assert!(matches!(blob.layer(), Err(PullError::MediaType)));
    }
}
