//! Project-scoped OCI Distribution client and verified input for containerd.

pub(crate) mod document;
mod network;
mod roots;
mod transport;

use network::AccessPolicy;

use crate::{Id, ImageDigest};
use document::{Blob, Document, ImageConfiguration, Manifest, Platform, MANIFEST_ACCEPT};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use transport::Session;

const MIB: u64 = 1024 * 1024;
const MAX_NAME: usize = 311;
const MAX_REPOSITORY: usize = 255;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PullError {
    Reference,
    Limits,
    Platform,
    Transport,
    Status,
    Redirect,
    Authentication,
    Timeout,
    Busy,
    MediaType,
    ManifestSize,
    ConfigSize,
    LayerCount,
    LayerSize,
    TotalSize,
    SizeMismatch,
    DigestMismatch,
    InvalidDocument,
    UnpackBudget(UnpackRefusal),
    Staging,
}

impl std::fmt::Display for PullError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnpackBudget(refusal) => write!(
                out,
                "registry pull: UnpackBudget ({}, entry {:?})",
                refusal.rule, refusal.entry
            ),
            _ => write!(out, "registry pull: {self:?}"),
        }
    }
}

impl std::error::Error for PullError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnpackRefusal {
    pub rule: &'static str,
    pub entry: String,
}

impl UnpackRefusal {
    pub(crate) fn at(rule: &'static str, entry: &str) -> PullError {
        const MAX_ENTRY: usize = 96;
        let mut bounded =
            String::from_utf8_lossy(&entry.as_bytes()[..entry.len().min(MAX_ENTRY)]).into_owned();
        if entry.len() > MAX_ENTRY {
            bounded.push_str("...");
        } else if bounded.is_empty() {
            bounded.push_str("<archive>");
        }
        PullError::UnpackBudget(Self {
            rule,
            entry: bounded,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegistryProject {
    pub organisation: Id,
    pub project: Id,
}

/// A trusted resolver may issue credentials specifically for this project,
/// source repository and exact token endpoint. The client never forwards them
/// from the registry origin or to another origin on redirect.
pub trait RegistryCredentials: Send + Sync {
    // The local resolver must be nonblocking. Its authorization is for the
    // exact source, project and token endpoint in this call.
    fn bearer_login(
        &self,
        project: RegistryProject,
        registry: &str,
        repository: &str,
        token_endpoint: &Url,
    ) -> Result<Option<RegistryLogin>, PullError>;
}

pub struct RegistryLogin {
    pub username: String,
    pub password: String,
}

#[derive(Clone, Copy, Debug)]
pub struct PullLimits {
    pub manifest_bytes: u64,
    pub config_bytes: u64,
    pub layer_count: usize,
    pub layer_bytes: u64,
    pub total_bytes: u64,
    pub expanded_bytes: u64,
    pub staging_bytes: u64,
    pub timeout: Duration,
    pub concurrent: usize,
}

impl Default for PullLimits {
    fn default() -> Self {
        Self {
            manifest_bytes: 1024 * 1024,
            config_bytes: 1024 * 1024,
            layer_count: 64,
            layer_bytes: 256 * MIB,
            total_bytes: 512 * MIB,
            expanded_bytes: 1024 * MIB,
            staging_bytes: 1024 * MIB,
            timeout: Duration::from_secs(120),
            concurrent: 16,
        }
    }
}

impl PullLimits {
    fn valid(self) -> bool {
        (1..=2 * MIB).contains(&self.manifest_bytes)
            && (1..=2 * MIB).contains(&self.config_bytes)
            && (1..=64).contains(&self.layer_count)
            && (1..=4 * 1024 * MIB).contains(&self.layer_bytes)
            && (1..=4 * 1024 * MIB).contains(&self.total_bytes)
            && (1..=16 * 1024 * MIB).contains(&self.expanded_bytes)
            && (1..=16 * 1024 * MIB).contains(&self.staging_bytes)
            && !self.timeout.is_zero()
            && self.timeout <= Duration::from_secs(300)
            && (1..=16).contains(&self.concurrent)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistryReference {
    name: Repository,
    selector: String,
}

impl RegistryReference {
    pub fn parse(value: &str) -> Result<Self, PullError> {
        if value.len() > MAX_NAME + 129 {
            return Err(PullError::Reference);
        }
        let (registry, reference) = value.split_once('/').ok_or(PullError::Reference)?;
        let (repository, selector) = if let Some((repo, digest)) = reference.split_once('@') {
            if !valid_digest(digest) {
                return Err(PullError::Reference);
            }
            (repo, digest)
        } else {
            let (repo, tag) = reference.rsplit_once(':').ok_or(PullError::Reference)?;
            if tag.is_empty()
                || tag.len() > 128
                || !tag.bytes().enumerate().all(|(index, ch)| {
                    ch.is_ascii_alphanumeric() || ch == b'_' || (index != 0 && b".-".contains(&ch))
                })
            {
                return Err(PullError::Reference);
            }
            (repo, tag)
        };
        Ok(Self {
            name: Repository::parse(registry, repository)?,
            selector: selector.into(),
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Repository {
    registry: String,
    repository: String,
}

impl Repository {
    fn parse(registry: &str, repository: &str) -> Result<Self, PullError> {
        if registry.len() + repository.len() + 1 > MAX_NAME
            || !valid_registry(registry)
            || !(1..=MAX_REPOSITORY).contains(&repository.len())
            || !repository.split('/').all(valid_component)
        {
            return Err(PullError::Reference);
        }
        Ok(Self {
            registry: registry.into(),
            repository: repository.into(),
        })
    }

    fn image(&self, digest: &str) -> Result<ImageDigest, PullError> {
        ImageDigest::try_from(format!("{}/{}@{digest}", self.registry, self.repository))
            .map_err(|_| PullError::Reference)
    }
}

/// Keep registry authorities unambiguous in both the HTTP client and OCI
/// digest references. Require a DNS name or IPv4, and allow explicit TLS ports.
pub(crate) fn valid_registry(registry: &str) -> bool {
    let host = match registry.split_once(':') {
        Some((host, port))
            if port
                .parse::<u16>()
                .is_ok_and(|value| value != 0 && value.to_string() == port) =>
        {
            host
        }
        Some(_) => return false,
        None => registry,
    };
    if host.len() > 253
        || !host.contains('.')
        || !host.split('.').all(|part| {
            (1..=63).contains(&part.len())
                && part.as_bytes()[0] != b'-'
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
        })
    {
        return false;
    }
    // URL parsers also interpret non-canonical numeric DNS names as IPv4.
    Url::parse(&format!("https://{registry}/")).is_ok_and(|url| url.host_str() == Some(host))
}

fn valid_component(component: &str) -> bool {
    let alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let mut name = component.as_bytes();
    if !name.first().is_some_and(|&ch| alnum(ch)) {
        return false;
    }
    while !name.is_empty() {
        name = &name[name.iter().take_while(|&&ch| alnum(ch)).count()..];
        if name.is_empty() {
            return true;
        }
        let separator = match name {
            [b'_', b'_', ..] => 2,
            [b'_' | b'.', ..] => 1,
            [b'-', ..] => name.iter().take_while(|&&ch| ch == b'-').count(),
            _ => return false,
        };
        name = &name[separator..];
        if !name.first().is_some_and(|&ch| alnum(ch)) {
            return false;
        }
    }
    false
}

fn valid_digest(digest: &str) -> bool {
    digest
        .strip_prefix("sha256:")
        .is_some_and(crate::spec::valid_hash)
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// A durable control record pins the source's root and the selected Linux
/// manifest before a placement can use it. The selected digest is the runtime
/// image identity. A worker revalidates the entire descriptor on pull.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedImage {
    name: Repository,
    root: Blob,
    manifest: Blob,
    platform: Platform,
}

impl ResolvedImage {
    /// The immutable source reference. Resolve this digest on another
    /// architecture to select that platform from the same index.
    pub fn root_digest(&self) -> Result<ImageDigest, PullError> {
        self.root.validate_digest()?;
        self.name.image(&self.root.digest)
    }

    pub fn image_digest(&self) -> Result<ImageDigest, PullError> {
        self.manifest.validate_digest()?;
        self.name.image(&self.manifest.digest)
    }
}

/// An opaque, one-use input that carries proof this project fetched every
/// referenced blob. The staged OCI archive has no name in the filesystem.
pub struct PulledImage {
    project: RegistryProject,
    image: ImageDigest,
    process: Result<ImageProcess, ImageProcessRefusal>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) archive: File,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) archive_bytes: u64,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) compressed: u64,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) expanded: u64,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) block_size: u64,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) chain: String,
    _permit: OwnedSemaphorePermit,
    _staged: StageLease,
}

/// Launch defaults derived from the verified config of the selected manifest.
/// `Entrypoint` and `Cmd` stay separate so a declared command or argument
/// list can replace them under the Kubernetes override rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageProcess {
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub environment: std::collections::BTreeMap<String, String>,
}

impl ImageProcess {
    /// The image's own process, `Entrypoint` followed by `Cmd`, if it is
    /// launchable under the shared argument rule.
    pub fn command(&self) -> Option<Vec<String>> {
        let command = [self.entrypoint.as_slice(), &self.cmd].concat();
        crate::spec::command_valid(&command).then_some(command)
    }
}

/// Why an image's launch defaults are not representable. `Command` means
/// an `Entrypoint` or `Cmd` item breaks the shared argument rule; the merged
/// process, including any declared override, is checked at launch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageProcessRefusal {
    Config,
    Platform,
    Command,
    Environment,
    WorkingDirectory,
    Volumes,
    Healthcheck,
}

impl ImageProcessRefusal {
    pub fn field(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Platform => "os",
            Self::Command => "Entrypoint/Cmd",
            Self::Environment => "Env",
            Self::WorkingDirectory => "WorkingDir",
            Self::Volumes => "Volumes",
            Self::Healthcheck => "Healthcheck",
        }
    }
}

impl PulledImage {
    pub fn image_digest(&self) -> &ImageDigest {
        &self.image
    }

    pub fn project(&self) -> RegistryProject {
        self.project
    }

    /// Returns None if this image's launch defaults are not representable
    /// by the runtime's fixed working directory, bounded arguments and
    /// environment. The executable is checked on the final process.
    pub fn process(&self) -> Option<&ImageProcess> {
        self.checked_process().ok()
    }

    pub fn checked_process(&self) -> Result<&ImageProcess, ImageProcessRefusal> {
        self.process.as_ref().map_err(|refusal| *refusal)
    }
}

/// Keep one independently limited client per applied project. The trusted
/// local reconciler supplies a private staging directory with project capacity.
pub struct RegistryClient {
    project: RegistryProject,
    credentials: Arc<dyn RegistryCredentials>,
    client: reqwest::Client,
    limits: PullLimits,
    staging: PathBuf,
    slots: Arc<Semaphore>,
    access: AccessPolicy,
    staged: Arc<AtomicU64>,
    #[cfg(test)]
    loopback_http: bool,
}

impl RegistryClient {
    pub fn new(
        project: RegistryProject,
        credentials: Arc<dyn RegistryCredentials>,
        staging: PathBuf,
        limits: PullLimits,
    ) -> Result<Self, PullError> {
        Self::with_private_addresses(project, credentials, staging, limits, &[])
    }

    /// Trusted operator configuration. Entries must be exact RFC1918 or ULA
    /// addresses. Node API and cluster endpoints must not be allow-listed.
    pub fn with_private_addresses(
        project: RegistryProject,
        credentials: Arc<dyn RegistryCredentials>,
        staging: PathBuf,
        limits: PullLimits,
        addresses: &[std::net::IpAddr],
    ) -> Result<Self, PullError> {
        Self::build_inner(
            project,
            credentials,
            staging,
            limits,
            AccessPolicy::with_private(addresses)?,
            false,
            None,
        )
    }

    #[cfg(feature = "native-fixture")]
    #[doc(hidden)]
    pub fn native_fixture(
        project: RegistryProject,
        credentials: Arc<dyn RegistryCredentials>,
        staging: PathBuf,
        limits: PullLimits,
        ca: Option<&[u8]>,
    ) -> Result<Self, PullError> {
        let ca = ca
            .map(reqwest::Certificate::from_pem)
            .transpose()
            .map_err(|_| PullError::Transport)?;
        Self::build_inner(
            project,
            credentials,
            staging,
            limits,
            AccessPolicy::loopback_fixture(),
            false,
            ca,
        )
    }

    #[cfg(test)]
    fn build(
        project: RegistryProject,
        credentials: Arc<dyn RegistryCredentials>,
        staging: PathBuf,
        limits: PullLimits,
        loopback_http: bool,
    ) -> Result<Self, PullError> {
        Self::build_inner(
            project,
            credentials,
            staging,
            limits,
            AccessPolicy::loopback_fixture(),
            loopback_http,
            None,
        )
    }

    fn build_inner(
        project: RegistryProject,
        credentials: Arc<dyn RegistryCredentials>,
        staging: PathBuf,
        limits: PullLimits,
        access: AccessPolicy,
        loopback_http: bool,
        fixture_ca: Option<reqwest::Certificate>,
    ) -> Result<Self, PullError> {
        if !limits.valid() {
            return Err(PullError::Limits);
        }
        let directory = std::fs::symlink_metadata(&staging).map_err(|_| PullError::Staging)?;
        if !directory.is_dir()
            || directory.mode() & 0o077 != 0
            || directory.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(PullError::Staging);
        }
        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .https_only(!loopback_http)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .pool_max_idle_per_host(0)
            .dns_resolver(Arc::new(access.clone()));
        let roots = match fixture_ca {
            Some(ca) => vec![ca],
            None => roots::system()?,
        };
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
        let client = builder.build().map_err(|_| PullError::Transport)?;
        Ok(Self {
            project,
            credentials,
            client,
            limits,
            staging,
            slots: Arc::new(Semaphore::new(limits.concurrent)),
            access,
            staged: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            loopback_http,
        })
    }

    pub async fn resolve(&self, reference: &RegistryReference) -> Result<ResolvedImage, PullError> {
        self.resolve_platform(reference, Platform::native()?).await
    }

    /// Resolve the selected image on behalf of a host of this architecture.
    pub async fn resolve_for_architecture(
        &self,
        reference: &RegistryReference,
        architecture: &str,
    ) -> Result<ResolvedImage, PullError> {
        let platform = match architecture {
            "x86_64" => Platform::Amd64,
            "aarch64" => Platform::Arm64,
            _ => return Err(PullError::Platform),
        };
        self.resolve_platform(reference, platform).await
    }

    async fn resolve_platform(
        &self,
        reference: &RegistryReference,
        platform: Platform,
    ) -> Result<ResolvedImage, PullError> {
        let _permit = self.reserve()?;
        self.bounded(async {
            let mut session = Session::new(self, &reference.name)?;
            let (root, bytes) = session.manifest(&reference.selector, None).await?;
            let manifest = match Document::parse(&root, &bytes)? {
                Document::Index(index) => {
                    let chosen = index.select(platform, self.limits.manifest_bytes)?;
                    let (manifest, bytes) = session.manifest(&chosen.digest, Some(&chosen)).await?;
                    self.resolve_configuration(&mut session, &manifest, &bytes, platform)
                        .await?;
                    manifest
                }
                Document::Manifest(_) => {
                    self.resolve_configuration(&mut session, &root, &bytes, platform)
                        .await?;
                    root.clone()
                }
            };
            Ok(ResolvedImage {
                name: reference.name.clone(),
                root,
                manifest,
                platform,
            })
        })
        .await
    }

    async fn resolve_configuration(
        &self,
        session: &mut Session<'_>,
        leaf: &Blob,
        bytes: &[u8],
        platform: Platform,
    ) -> Result<(), PullError> {
        let manifest = Document::parse(leaf, bytes)?.manifest()?;
        session.check_total(manifest.validate(self.limits)?)?;
        let config = session.config(&manifest.config).await?;
        ImageConfiguration::parse(&config, platform, manifest.layers.len())?;
        Ok(())
    }

    pub async fn pull(&self, resolved: &ResolvedImage) -> Result<PulledImage, PullError> {
        let permit = self.reserve()?;
        self.bounded(self.stage(resolved, permit)).await
    }

    fn reserve(&self) -> Result<OwnedSemaphorePermit, PullError> {
        self.slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| PullError::Busy)
    }

    async fn bounded<T>(
        &self,
        future: impl std::future::Future<Output = Result<T, PullError>>,
    ) -> Result<T, PullError> {
        tokio::time::timeout(self.limits.timeout, future)
            .await
            .map_err(|_| PullError::Timeout)?
    }

    async fn stage(
        &self,
        resolved: &ResolvedImage,
        permit: OwnedSemaphorePermit,
    ) -> Result<PulledImage, PullError> {
        let platform = Platform::native()?;
        if platform != resolved.platform {
            return Err(PullError::Platform);
        }
        let name = Repository::parse(&resolved.name.registry, &resolved.name.repository)?;
        let mut session = Session::new(self, &name)?;
        let (root, root_bytes) = session
            .manifest(&resolved.root.digest, Some(&resolved.root))
            .await?;
        let (leaf, bytes) = match Document::parse(&root, &root_bytes)? {
            Document::Index(index) => {
                let chosen = index.select(platform, self.limits.manifest_bytes)?;
                if chosen != resolved.manifest {
                    return Err(PullError::InvalidDocument);
                }
                session.manifest(&chosen.digest, Some(&chosen)).await?
            }
            Document::Manifest(_) if root == resolved.manifest => (root, root_bytes),
            Document::Manifest(_) => return Err(PullError::InvalidDocument),
        };
        let manifest = Document::parse(&leaf, &bytes)?.manifest()?;
        let compressed = manifest.validate(self.limits)?;
        session.check_total(compressed)?;
        let image = resolved.image_digest()?;
        let config_bytes = session.config(&manifest.config).await?;
        let config = ImageConfiguration::parse(&config_bytes, platform, manifest.layers.len())?;
        let block_size = rustix::fs::statvfs(&self.staging)
            .map_err(|_| PullError::Staging)?
            .f_frsize
            .max(4096);
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": document::OCI_INDEX,
            "manifests": [{
                "digest": leaf.digest,
                "size": leaf.size,
                "mediaType": leaf.media_type,
                "annotations": { "io.containerd.image.name": image.as_str() },
            }],
        });
        let index = serde_json::to_vec(&index).map_err(|_| PullError::Staging)?;
        let layout = br#"{"imageLayoutVersion":"1.0.0"}"#;
        let archive_bytes = std::iter::once(leaf.size)
            .chain(std::iter::once(manifest.config.size))
            .chain(manifest.layers.iter().map(|layer| layer.size))
            .chain([index.len() as u64, layout.len() as u64])
            .map(|size| 512 + size.div_ceil(512) * 512)
            .sum::<u64>()
            + 1024;
        let staged = StageLease::reserve(&self.staged, archive_bytes, self.limits.staging_bytes)?;
        let mut archive = self.temp()?;
        append_blob(&mut archive, &leaf, &bytes)?;
        append_blob(&mut archive, &manifest.config, &config_bytes)?;
        let expanded = self
            .layers(&mut session, &mut archive, &manifest, &config, block_size)
            .await?;
        append(&mut archive, "index.json", &index)?;
        append(&mut archive, "oci-layout", layout)?;
        // Keep the reservation with the file if the caller times out during sync.
        let (archive, staged) = tokio::task::spawn_blocking(move || {
            let (archive, actual) = seal(archive, File::sync_all)?;
            if actual != archive_bytes {
                return Err(PullError::Staging);
            }
            Ok((archive, staged))
        })
        .await
        .map_err(|_| PullError::Staging)??;
        Ok(PulledImage {
            project: self.project,
            image,
            process: document::image_process(&config_bytes),
            archive,
            archive_bytes,
            compressed,
            expanded,
            block_size,
            chain: config.chain()?,
            _permit: permit,
            _staged: staged,
        })
    }

    async fn layers(
        &self,
        session: &mut Session<'_>,
        archive: &mut File,
        manifest: &Manifest,
        config: &ImageConfiguration,
        block_size: u64,
    ) -> Result<u64, PullError> {
        let mut remaining = self.limits.expanded_bytes;
        for (blob, diff_id) in manifest.layers.iter().zip(&config.rootfs.diff_ids) {
            let layer = blob.layer()?;
            let mut budget = crate::unpack::LayerBudget::new(
                &layer,
                remaining,
                block_size,
                self.limits.expanded_bytes - remaining,
            );
            let mut response = session.blob(blob).await?;
            header(archive, &blob_path(blob), blob.size)?;
            while let Some(chunk) = response.next().await? {
                budget.push(chunk.as_ref())?;
                archive
                    .write_all(chunk.as_ref())
                    .map_err(|_| PullError::Staging)?;
            }
            remaining = budget.finish_with_diff(Some(diff_id))?;
            pad(archive, blob.size)?;
        }
        Ok(self.limits.expanded_bytes - remaining)
    }

    fn temp(&self) -> Result<File, PullError> {
        tempfile::tempfile_in(&self.staging).map_err(|_| PullError::Staging)
    }

    fn scheme(&self) -> &'static str {
        #[cfg(test)]
        if self.loopback_http {
            return "http";
        }
        "https"
    }
}

struct StageLease {
    staged: Arc<AtomicU64>,
    bytes: u64,
}

impl StageLease {
    fn reserve(staged: &Arc<AtomicU64>, bytes: u64, limit: u64) -> Result<Self, PullError> {
        staged
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(bytes).filter(|&next| next <= limit)
            })
            .map_err(|_| PullError::Staging)?;
        Ok(Self {
            staged: staged.clone(),
            bytes,
        })
    }
}

impl Drop for StageLease {
    fn drop(&mut self) {
        self.staged.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

fn blob_path(blob: &Blob) -> String {
    format!("blobs/sha256/{}", &blob.digest["sha256:".len()..])
}

fn append_blob(archive: &mut File, blob: &Blob, bytes: &[u8]) -> Result<(), PullError> {
    append(archive, &blob_path(blob), bytes)
}

fn append(archive: &mut File, path: &str, data: &[u8]) -> Result<(), PullError> {
    let size = data.len() as u64;
    header(archive, path, size)?;
    archive.write_all(data).map_err(|_| PullError::Staging)?;
    pad(archive, size)
}

fn header(archive: &mut File, path: &str, size: u64) -> Result<(), PullError> {
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o600);
    header.set_size(size);
    header.set_path(path).map_err(|_| PullError::Staging)?;
    header.set_cksum();
    archive
        .write_all(header.as_bytes())
        .map_err(|_| PullError::Staging)
}

fn pad(archive: &mut File, size: u64) -> Result<(), PullError> {
    let padding = (512 - size % 512) % 512;
    archive
        .write_all(&[0; 512][..padding as usize])
        .map_err(|_| PullError::Staging)
}

fn seal(
    mut archive: File,
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> Result<(File, u64), PullError> {
    archive
        .write_all(&[0; 1024])
        .map_err(|_| PullError::Staging)?;
    let size = archive.stream_position().map_err(|_| PullError::Staging)?;
    sync(&archive).map_err(|_| PullError::Staging)?;
    archive.rewind().map_err(|_| PullError::Staging)?;
    Ok((archive, size))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn fixture_image(project: RegistryProject, image: ImageDigest) -> PulledImage {
    PulledImage {
        project,
        image,
        process: Err(ImageProcessRefusal::Config),
        archive: tempfile::tempfile().unwrap(),
        archive_bytes: 0,
        compressed: 0,
        expanded: 0,
        block_size: 4096,
        chain: String::new(),
        _permit: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        _staged: StageLease::reserve(&Arc::new(AtomicU64::new(0)), 0, 0).unwrap(),
    }
}
