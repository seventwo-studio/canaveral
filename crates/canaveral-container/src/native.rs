mod disk;
use crate::image::{image_document, ImageDocument};
use disk::Disk;
pub use disk::ImageDiskBudget;
mod cgroup;
use crate::oci;
use crate::unpack::LayerBudget;
pub use cgroup::CgroupBudget;
use cgroup::Cgroups;
mod rpc;
mod wire;

use crate::runtime::{Engine, EngineMember, ExclusionInventory, Probe, PruneResult, Target};
use crate::{spec, AuthorityFloors, ContainerSpec, Effect, Error, Id, PruneFailure, Runtime};
use prost::Message;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use wire as w;

const ROOT: &str = "canaveral.journal";
const OWNER: &str = oci::OWNER;
const STAMP: &str = "canaveral.operation";
const PHASE: &str = "canaveral.phase";
const NETWORK: &str = "canaveral.network";
const SNAPSHOT_GC_ROOT: &str = "containerd.io/gc.root";
const SNAPSHOTTER: &str = "overlayfs";
const RUNTIME: &str = "io.containerd.runc.v2";

/// A binary pinned by a trusted installation receipt.
pub struct VerifiedTool {
    path: PathBuf,
    sha256: String,
}

impl VerifiedTool {
    pub fn new(path: PathBuf, sha256: String) -> Result<Self, Error> {
        let tool = Self { path, sha256 };
        tool.verify()?;
        Ok(tool)
    }

    fn verify(&self) -> Result<(), Error> {
        if !spec::valid_hash(&self.sha256) || self.path.canonicalize()? != self.path {
            return Err(Error::PrivateDirectory);
        }
        let file = std::fs::symlink_metadata(&self.path)?;
        if !file.is_file()
            || file.uid() != 0
            || file.mode() & 0o022 != 0
            || file.mode() & 0o100 == 0
            || self.path.ancestors().skip(1).any(|ancestor| {
                std::fs::symlink_metadata(ancestor).map_or(true, |dir| {
                    !dir.is_dir() || dir.uid() != 0 || dir.mode() & 0o022 != 0
                })
            })
        {
            return Err(Error::PrivateDirectory);
        }
        let mut hash = Sha256::new();
        io::copy(&mut File::open(&self.path)?, &mut hash)?;
        if format!("{:x}", hash.finalize()) != self.sha256 {
            return Err(Error::EngineUnavailable);
        }
        Ok(())
    }

    fn path_string(&self) -> Result<String, Error> {
        self.path
            .to_str()
            .map(str::to_owned)
            .ok_or(Error::PrivateDirectory)
    }
}

pub struct ContainerdConfig {
    pub organisation: Id,
    pub supervisor_key: Option<[u8; 32]>,
    pub cgroups: CgroupBudget,
    pub image_disk: ImageDiskBudget,
    pub socket: PathBuf,
    pub version: String,
    pub ctr: VerifiedTool,
    pub shim: VerifiedTool,
    pub runc: VerifiedTool,
}

/// A synchronous controller for a separately supervised, private containerd.
pub type Containerd = Runtime;

struct Native {
    config: ContainerdConfig,
    executor: tokio::runtime::Runtime,
    cgroups: Cgroups,
    disk: Disk,
    uid: u32,
}

impl Runtime {
    pub fn open(
        path: &Path,
        config: ContainerdConfig,
        floors: &AuthorityFloors,
    ) -> Result<Self, Error> {
        let uid = rustix::process::geteuid().as_raw();
        verify_socket(&config.socket, uid)?;
        config.ctr.verify()?;
        config.shim.verify()?;
        config.runc.verify()?;
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let disk = Disk::open(&config.image_disk, path)?;
        let cgroups = Cgroups::open(&config.cgroups)?;
        let config_key = config.supervisor_key;
        let native = Native {
            config,
            executor,
            cgroups,
            disk,
            uid,
        };
        native.executor.block_on(native.check_version())?;
        native.cgroups.configure()?;
        Self::build(
            path,
            native.config.organisation,
            floors,
            Box::new(native),
            config_key,
        )
    }
}

fn verify_socket(path: &Path, uid: u32) -> Result<(), Error> {
    let parent = path.parent().ok_or(Error::PrivateDirectory)?;
    let socket = std::fs::symlink_metadata(path)?;
    let directory = std::fs::symlink_metadata(parent)?;
    if path.canonicalize()? != path
        || !socket.file_type().is_socket()
        || socket.uid() != uid
        || socket.mode() & 0o077 != 0
        || !directory.is_dir()
        || directory.uid() != uid
        || directory.mode() & 0o7777 != 0o700
    {
        return Err(Error::PrivateDirectory);
    }
    Ok(())
}

impl Engine for Native {
    fn probe(&mut self, target: &Target<'_>) -> Result<Probe, Error> {
        self.executor.block_on(self.inspect(target))
    }

    fn exclusion_inventory(&mut self, target: &Target<'_>) -> Result<ExclusionInventory, Error> {
        self.executor.block_on(async {
            use std::io::ErrorKind;
            use tokio::net::UnixStream;
            match tokio::time::timeout(
                Duration::from_secs(8),
                UnixStream::connect(&self.config.socket),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(err))
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    return Ok(ExclusionInventory::Unreachable)
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => return Err(Error::EngineUnavailable),
            }
            let probe = self.inspect(target).await?;
            if probe.states.len() == target.spec.containers.len()
                && !probe.owned_artifacts
                && probe
                    .states
                    .iter()
                    .all(|state| matches!(state, EngineMember::Missing | EngineMember::Removed))
                && self.cgroups.replica_empty(target.root, target.execution)?
            {
                Ok(ExclusionInventory::Absent)
            } else {
                Ok(ExclusionInventory::Present)
            }
        })
    }

    fn prune(
        &mut self,
        root: uuid::Uuid,
        execution: crate::Execution,
        image: &crate::ImageDigest,
    ) -> Result<PruneResult, Error> {
        self.executor.block_on(async {
            self.check_version().await?;
            self.disk.check_journal()?;
            let org = execution.namespace();
            let namespace = required(self.namespace(&org).await?)?;
            if namespace.name != org
                || namespace.labels.get(ROOT) != Some(&root.to_string())
                || namespace.labels.get("canaveral.organisation")
                    != Some(&uuid::Uuid::from(execution.organisation).to_string())
            {
                return Err(Error::EngineUnavailable);
            }
            let Some(registered) = self.registered_image(&org, image).await? else {
                return Ok(PruneResult::Pruned);
            };
            let target = required(registered.target)?;
            if registered.name != image.as_str()
                || registered.labels.get(ROOT) != Some(&root.to_string())
                || target.digest != image.digest()
            {
                return Err(Error::EngineUnavailable);
            }
            let containers = required(
                self.rpc::<w::Containers>(&org, w::CONTAINERS, "List", w::Empty {})
                    .await?,
            )?;
            if containers
                .containers
                .iter()
                .any(|object| object.image == image.as_str())
            {
                // Prune admission excludes every live journal reference.
                // A positive engine reference therefore needs reconciliation
                // outside this prune; leave both the image and object intact.
                return Ok(PruneResult::Failed(PruneFailure::ImageReferenced));
            }
            required(
                self.rpc::<w::Empty>(
                    &org,
                    w::IMAGES,
                    "Delete",
                    w::DeleteImage {
                        name: registered.name,
                        sync: true,
                        target: Some(target),
                    },
                )
                .await?,
            )?;
            if self.registered_image(&org, image).await?.is_some() {
                return Err(Error::EngineUnavailable);
            }
            Ok(PruneResult::Pruned)
        })
    }

    fn dispatch(
        &mut self,
        target: &Target<'_>,
        prior: Option<uuid::Uuid>,
        effect: Effect,
    ) -> Result<(), Error> {
        self.executor.block_on(async {
            self.check_version().await?;
            self.disk.check_journal()?;
            match effect {
                Effect::Create => {
                    tokio::time::timeout(Duration::from_secs(180), self.create(target))
                        .await
                        .map_err(|_| Error::EngineUnavailable)?
                }
                _ => {
                    let prior = prior.ok_or(Error::EngineUnavailable)?;
                    tokio::time::timeout(
                        Duration::from_secs(90),
                        self.change(target, prior, effect),
                    )
                    .await
                    .map_err(|_| Error::EngineUnavailable)?
                }
            }
        })
    }

    fn converge(
        &mut self,
        target: &Target<'_>,
        preceding: uuid::Uuid,
        effect: Effect,
    ) -> Result<(), Error> {
        self.executor.block_on(async {
            self.check_version().await?;
            self.disk.check_journal()?;
            tokio::time::timeout(
                Duration::from_secs(90),
                self.contain(target, preceding, effect),
            )
            .await
            .map_err(|_| Error::EngineUnavailable)?
        })
    }
}

fn required<T>(value: Option<T>) -> Result<T, Error> {
    value.ok_or(Error::EngineUnavailable)
}

fn require_predecessor<T>(
    lookup: Result<Option<T>, Error>,
    matches: impl FnOnce(&T) -> Result<bool, Error>,
) -> Result<T, Error> {
    let object = required(lookup?)?;
    if matches(&object)? {
        Ok(object)
    } else {
        Err(Error::NoEffect)
    }
}

#[cfg(test)]
#[test]
fn predecessor_lookup_preserves_transient_errors() {
    assert!(matches!(
        require_predecessor::<()>(Err(Error::EngineUnavailable), |_| Ok(true)),
        Err(Error::EngineUnavailable)
    ));
    assert!(matches!(
        require_predecessor::<()>(Ok(None), |_| Ok(true)),
        Err(Error::EngineUnavailable)
    ));
    assert!(matches!(
        require_predecessor(Ok(Some(())), |_| Ok(false)),
        Err(Error::NoEffect)
    ));
}

fn labels(target: &Target<'_>) -> BTreeMap<String, String> {
    BTreeMap::from([
        (ROOT.into(), target.root.to_string()),
        (OWNER.into(), target.execution.owner()),
    ])
}

fn has(actual: &BTreeMap<String, String>, required: &BTreeMap<String, String>) -> bool {
    required
        .iter()
        .all(|(key, value)| actual.get(key) == Some(value))
}

fn snapshot_key(id: &str) -> w::SnapshotKey {
    w::SnapshotKey {
        snapshotter: SNAPSHOTTER.into(),
        key: id.into(),
    }
}

impl Native {
    fn socket(&self) -> Result<rpc::Socket<'_>, Error> {
        verify_socket(&self.config.socket, self.uid)?;
        Ok(rpc::Socket {
            path: &self.config.socket,
            uid: self.uid,
            cgroups: &self.cgroups,
        })
    }

    async fn rpc<T: Message + Default>(
        &self,
        org: &str,
        service: &str,
        method: &str,
        message: impl Message,
    ) -> Result<Option<T>, Error> {
        self.socket()?.invoke(org, service, method, message).await
    }

    async fn check_version(&self) -> Result<(), Error> {
        let response = required(
            self.rpc::<w::Version>("default", w::VERSION, "Version", w::Empty {})
                .await?,
        )?;
        if response.version.trim_start_matches('v') != self.config.version {
            return Err(Error::EngineUnavailable);
        }
        Ok(())
    }

    async fn namespace(&self, org: &str) -> Result<Option<w::Namespace>, Error> {
        // The pinned service's Get returns empty labels for both a missing
        // namespace and an actual unlabeled namespace. List distinguishes
        // them, without ever adopting an unlabeled object.
        let listing = required(
            self.rpc::<w::Namespaces>(org, w::NAMESPACES, "List", w::Empty {})
                .await?,
        )?;
        Ok(listing
            .namespaces
            .into_iter()
            .find(|namespace| namespace.name == org))
    }

    fn owns_namespace(target: &Target<'_>, namespace: &w::Namespace) -> bool {
        namespace.name == target.execution.namespace()
            && namespace.labels.get(ROOT) == Some(&target.root.to_string())
            && namespace.labels.get("canaveral.organisation")
                == Some(&uuid::Uuid::from(target.execution.organisation).to_string())
            && target
                .namespace_owner
                .is_some_and(|owner| namespace.labels.get(OWNER) == Some(&owner.owner()))
    }

    async fn container(&self, org: &str, id: &str) -> Result<Option<w::Container>, Error> {
        self.rpc::<w::ContainerReply>(org, w::CONTAINERS, "Get", w::Name::from(id))
            .await?
            .map(|response| required(response.container))
            .transpose()
    }

    async fn snapshot(&self, org: &str, id: &str) -> Result<Option<w::Snapshot>, Error> {
        self.rpc::<w::SnapshotReply>(org, w::SNAPSHOTS, "Stat", snapshot_key(id))
            .await?
            .map(|response| required(response.info))
            .transpose()
    }

    async fn task(&self, org: &str, id: &str) -> Result<Option<w::Task>, Error> {
        self.rpc::<w::TaskReply>(org, w::TASKS, "Get", w::Name::from(id))
            .await?
            .map(|reply| {
                let task = required(reply.process)?;
                if task.id != id || (!task.container_id.is_empty() && task.container_id != id) {
                    return Err(Error::EngineUnavailable);
                }
                Ok(task)
            })
            .transpose()
    }

    fn task_in_cgroup(&self, target: &Target<'_>, id: &str, pid: u32) -> Result<bool, Error> {
        if pid == 0 || self.cgroup_empty(target, id)? {
            return Ok(false);
        }
        let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        let path = self.cgroups.oci_path(target.root, target.execution, id);
        Ok(membership
            .lines()
            .any(|line| line.strip_prefix("0::") == Some(&path)))
    }

    fn cgroup_empty(&self, target: &Target<'_>, id: &str) -> Result<bool, Error> {
        let Some(group) = self.cgroups.member(target.root, target.execution, id)? else {
            return Ok(true);
        };
        cgroup::empty(&group)
    }

    fn owns_container(
        &self,
        target: &Target<'_>,
        member: &ContainerSpec,
        id: &str,
        container: &w::Container,
        require_current_policy: bool,
    ) -> Result<bool, Error> {
        let Some(spec) = &container.spec else {
            return Ok(false);
        };
        let runtime = self.runc_options()?;
        Ok(container.id == id
            && has(&container.labels, &labels(target))
            && container
                .labels
                .get(NETWORK)
                .is_some_and(|network| network == "isolated-placeholder")
            && container.snapshotter == SNAPSHOTTER
            && container.snapshot_key == id
            && container.image == member.image.as_str()
            && spec.type_url == oci::SPEC_TYPE
            && oci::matches_spec(
                member,
                &self.cgroups.oci_path(target.root, target.execution, id),
                &target.execution.owner(),
                &spec.value,
                std::env::consts::ARCH,
                require_current_policy,
            )?
            && container.runtime.as_ref().is_some_and(|actual| {
                actual.name == RUNTIME
                    && actual.options.as_ref().is_some_and(|options| {
                        options.type_url == runtime.type_url && options.value == runtime.value
                    })
            }))
    }

    fn runc_options(&self) -> Result<w::Any, Error> {
        Ok(w::Any {
            type_url: "containerd.runc.v1.Options".into(),
            value: w::RuncOptions {
                binary_name: self.config.runc.path_string()?,
            }
            .encode_to_vec(),
        })
    }

    fn owns_snapshot(target: &Target<'_>, id: &str, snapshot: &w::Snapshot) -> bool {
        snapshot.name == id && snapshot.kind == 2 && has(&snapshot.labels, &labels(target))
    }

    async fn inspect(&self, target: &Target<'_>) -> Result<Probe, Error> {
        use EngineMember::*;
        let org = target.execution.namespace();
        let namespace = self.namespace(&org).await?;
        if namespace
            .as_ref()
            .is_some_and(|namespace| !Self::owns_namespace(target, namespace))
        {
            return Ok(Probe {
                states: vec![Foreign; target.spec.containers.len()],
                other: vec![org],
                owned_artifacts: false,
            });
        }
        if namespace.is_none() {
            let mut states = Vec::new();
            for member in &target.spec.containers {
                states.push(
                    if self.cgroup_empty(target, &target.execution.object(&member.name))? {
                        Missing
                    } else {
                        Unknown
                    },
                );
            }
            return Ok(Probe {
                states,
                other: Vec::new(),
                owned_artifacts: false,
            });
        }
        let mut states = Vec::new();
        for member in &target.spec.containers {
            let id = target.execution.object(&member.name);
            let container = self.container(&org, &id).await?;
            let snapshot = self.snapshot(&org, &id).await?;
            if container.is_none() && snapshot.is_none() {
                let absent = self.task(&org, &id).await?.is_none()
                    && self
                        .cgroups
                        .member(target.root, target.execution, &id)?
                        .is_none();
                states.push(if absent { Removed } else { Unknown });
                continue;
            }
            let state = match (container, snapshot) {
                (Some(container), Some(snapshot))
                    if self.owns_container(target, member, &id, &container, false)?
                        && Self::owns_snapshot(target, &id, &snapshot) =>
                {
                    if container.labels.get(STAMP) != Some(&target.stamp.to_string()) {
                        Unknown
                    } else {
                        match self.task(&org, &id).await? {
                            Some(task)
                                if task.state == 2
                                    && self.task_in_cgroup(target, &id, task.pid)? =>
                            {
                                Running
                            }
                            Some(task) if task.state == 3 && task.exited_at.is_some() => {
                                Exited(task.exit_status)
                            }
                            None if self.cgroup_empty(target, &id)? => {
                                match container.labels.get(PHASE).map(String::as_str) {
                                    Some("prepared") => Prepared,
                                    Some("stopped") => Stopped,
                                    _ => Unknown,
                                }
                            }
                            _ => Unknown,
                        }
                    }
                }
                (Some(container), _)
                    if !self.owns_container(target, member, &id, &container, false)? =>
                {
                    Foreign
                }
                (_, Some(snapshot)) if !Self::owns_snapshot(target, &id, &snapshot) => Foreign,
                (None, Some(_))
                    if self.task(&org, &id).await?.is_none()
                        && self.cgroup_empty(target, &id)? =>
                {
                    Stopped
                }
                _ => Unknown,
            };
            states.push(state);
        }
        if states
            .iter()
            .all(|state| matches!(state, Removed | Stopped))
            && !self.cgroups.replica_empty(target.root, target.execution)?
        {
            states.fill(Unknown);
        }
        let list = required(
            self.rpc::<w::Containers>(&org, w::CONTAINERS, "List", w::Empty {})
                .await?,
        )?;
        let wanted = labels(target);
        let mut owned_artifacts = list
            .containers
            .iter()
            .any(|container| has(&container.labels, &wanted));
        let mut other: Vec<_> = list
            .containers
            .into_iter()
            .map(|container| container.id)
            .collect();
        let tasks = required(
            self.rpc::<w::Tasks>(&org, w::TASKS, "List", w::Empty {})
                .await?,
        )?;
        other.extend(tasks.tasks.into_iter().map(|task| task.id));
        let socket = self.socket()?;
        let snapshots = required(
            socket
                .invoke_stream::<w::SnapshotList>(
                    &org,
                    w::SNAPSHOTS,
                    "List",
                    w::Name::from(SNAPSHOTTER),
                )
                .await?,
        )?;
        // Committed layers belong to the immutable image cache. All active
        // snapshots and views are independently visible to the ownership gate.
        for snapshot in snapshots.into_iter().flat_map(|batch| batch.infos) {
            owned_artifacts |= has(&snapshot.labels, &wanted);
            if snapshot.kind != 3 {
                other.push(snapshot.name);
            }
        }
        Ok(Probe {
            states,
            other,
            owned_artifacts,
        })
    }

    async fn create(&self, target: &Target<'_>) -> Result<(), Error> {
        let org = target.execution.namespace();
        let probe = self.inspect(target).await?;
        if !probe
            .states
            .iter()
            .all(|state| matches!(state, EngineMember::Missing | EngineMember::Removed))
        {
            return Err(Error::EngineUnavailable);
        }
        if self.namespace(&org).await?.is_none() {
            let owner = target.namespace_owner.ok_or(Error::NoEffect)?;
            let mut ownership = labels(target);
            ownership.insert(OWNER.into(), owner.owner());
            ownership.insert(
                "canaveral.organisation".into(),
                uuid::Uuid::from(target.execution.organisation).to_string(),
            );
            let namespace = w::Namespace {
                name: org.clone(),
                labels: ownership,
            };
            required(
                self.rpc::<w::NamespaceReply>(
                    &org,
                    w::NAMESPACES,
                    "Create",
                    w::NamespaceReply {
                        namespace: Some(namespace),
                    },
                )
                .await?,
            )?;
        }
        let namespace = required(self.namespace(&org).await?)?;
        if !Self::owns_namespace(target, &namespace) {
            return Err(Error::EngineUnavailable);
        }
        let mut images = BTreeMap::new();
        for member in &target.spec.containers {
            if !images.contains_key(member.image.as_str()) {
                let chain = self
                    .pull(target.root, &org, &member.image)
                    .await
                    .map_err(|error| {
                        #[cfg(feature = "native-fixture")]
                        if std::env::var_os("CNV_CONTAINER_FIXTURE").is_some() {
                            eprintln!("image preparation failed: {error}");
                        }
                        let _ = error;
                        Error::NoEffect
                    })?;
                images.insert(member.image.as_str(), chain);
            }
        }
        for member in &target.spec.containers {
            let id = target.execution.object(&member.name);
            let chain = images
                .get(member.image.as_str())
                .ok_or(Error::EngineUnavailable)?;
            // Garbage collection can run between snapshot Prepare and
            // container Create. Destroy removes this owned GC root explicitly.
            let mut active_labels = labels(target);
            active_labels.insert(SNAPSHOT_GC_ROOT.into(), "canaveral".into());
            let create = w::Prepare {
                snapshotter: SNAPSHOTTER.into(),
                key: id.clone(),
                parent: chain.clone(),
                labels: active_labels,
            };
            required(
                self.rpc::<w::Mounts>(&org, w::SNAPSHOTS, "Prepare", create)
                    .await?,
            )?;
            let mut object_labels = labels(target);
            object_labels.insert(STAMP.into(), target.stamp.to_string());
            object_labels.insert(PHASE.into(), "prepared".into());
            object_labels.insert(NETWORK.into(), "isolated-placeholder".into());
            let container = w::Container {
                id: id.clone(),
                labels: object_labels,
                image: member.image.as_str().into(),
                runtime: Some(w::Runtime {
                    name: RUNTIME.into(),
                    options: Some(self.runc_options()?),
                }),
                spec: Some(w::Any {
                    type_url: oci::SPEC_TYPE.into(),
                    value: oci::spec(
                        member,
                        &self.cgroups.oci_path(target.root, target.execution, &id),
                        &target.execution.owner(),
                    )?,
                }),
                snapshotter: SNAPSHOTTER.into(),
                snapshot_key: id,
            };
            required(
                self.rpc::<w::ContainerReply>(
                    &org,
                    w::CONTAINERS,
                    "Create",
                    w::ContainerReply {
                        container: Some(container),
                    },
                )
                .await?,
            )?;
        }
        if self
            .inspect(target)
            .await?
            .states
            .iter()
            .all(|state| *state == EngineMember::Prepared)
        {
            Ok(())
        } else {
            Err(Error::EngineUnavailable)
        }
    }

    async fn registered_image(
        &self,
        org: &str,
        image: &crate::ImageDigest,
    ) -> Result<Option<w::Image>, Error> {
        self.rpc::<w::ImageReply>(org, w::IMAGES, "Get", w::Name::from(image.as_str()))
            .await?
            .map(|reply| required(reply.image))
            .transpose()
    }

    async fn pull(
        &self,
        root: uuid::Uuid,
        org: &str,
        image: &crate::ImageDigest,
    ) -> Result<String, Error> {
        self.config.ctr.verify()?;
        let platform = match std::env::consts::ARCH {
            "x86_64" => "linux/amd64",
            "aarch64" => "linux/arm64",
            _ => return Err(Error::NoEffect),
        };
        let label = format!("{ROOT}={root}");
        if self.registered_image(org, image).await?.is_none() {
            self.ctr(
                org,
                &[
                    "content",
                    "fetch",
                    "--metadata-only",
                    "--platform",
                    platform,
                    "--label",
                    &label,
                    "--",
                    image.as_str(),
                ],
            )
            .await?;
        }
        let registered = required(self.registered_image(org, image).await?)?;
        if registered.name != image.as_str()
            || registered.labels.get(ROOT) != Some(&root.to_string())
            || required(registered.target)?.digest != image.digest()
        {
            return Err(Error::EngineUnavailable);
        }
        let document = self
            .ctr(org, &["content", "get", "--", image.digest()])
            .await?;
        let mut metadata = image_document(&document, image.digest(), self.disk.max_image_bytes)?;
        if let ImageDocument::Manifest(digest) = metadata {
            let selected = self.ctr(org, &["content", "get", "--", &digest]).await?;
            metadata = image_document(&selected, &digest, self.disk.max_image_bytes)?;
        }
        let ImageDocument::Layers {
            compressed_bytes,
            layers,
        } = metadata
        else {
            return Err(Error::EngineUnavailable);
        };
        self.disk
            .check_cache(compressed_bytes.saturating_add(16 * 1024 * 1024))?;
        // Fetch by digest without unpack. Validate the same immutable bytes
        // and reject oversized archives before overlayfs sees any layer.
        self.ctr(
            org,
            &[
                "content",
                "fetch",
                "--platform",
                platform,
                "--label",
                &label,
                "--",
                image.as_str(),
            ],
        )
        .await?;
        let block_size = self.disk.cache_block_size()?;
        let mut remaining = self.disk.max_image_bytes;
        for layer in &layers {
            let mut budget = LayerBudget::new(
                layer,
                remaining,
                block_size,
                self.disk.max_image_bytes - remaining,
            );
            self.ctr_transfer(org, &["content", "get", "--", &layer.digest], |data| {
                budget.push(data)
            })
            .await?;
            remaining = budget.finish()?;
        }
        let expanded = self.disk.max_image_bytes - remaining;
        self.disk
            .check_cache(expanded.saturating_add(16 * 1024 * 1024))?;
        let output = self
            .ctr(
                org,
                &[
                    "images",
                    "pull",
                    "--local",
                    "--platform",
                    platform,
                    "--snapshotter",
                    SNAPSHOTTER,
                    "--sync-fs",
                    "--label",
                    &label,
                    "--print-chainid",
                    "--",
                    image.as_str(),
                ],
            )
            .await?;
        let text = std::str::from_utf8(&output).map_err(|_| Error::EngineUnavailable)?;
        let mut chain = text
            .lines()
            .filter_map(|line| line.strip_prefix("image chain ID: "));
        let chain_id = required(chain.next())?.trim();
        if chain.next().is_some()
            || !chain_id
                .strip_prefix("sha256:")
                .is_some_and(spec::valid_hash)
        {
            return Err(Error::EngineUnavailable);
        }
        let registered = required(self.registered_image(org, image).await?)?;
        if registered.labels.get(ROOT) != Some(&root.to_string())
            || required(registered.target)?.digest != image.digest()
        {
            return Err(Error::EngineUnavailable);
        }
        Ok(chain_id.into())
    }

    async fn ctr(&self, org: &str, arguments: &[&str]) -> Result<Vec<u8>, Error> {
        let mut output = Vec::new();
        self.ctr_transfer(org, arguments, |data| {
            if output.len() + data.len() > 2 * 1024 * 1024 {
                return Err(Error::EngineUnavailable);
            }
            output.extend(data);
            Ok(())
        })
        .await?;
        Ok(output)
    }

    async fn ctr_transfer(
        &self,
        org: &str,
        arguments: &[&str],
        mut receive: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        verify_socket(&self.config.socket, self.uid)?;
        self.disk.check_cache(8 * 1024 * 1024)?;
        let mut command = tokio::process::Command::new(&self.config.ctr.path);
        command
            .env_clear()
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .arg("--address")
            .arg(&self.config.socket)
            .args(["--namespace", org, "--timeout", "90s"])
            .args(arguments);
        let mut child = command.spawn()?;
        let mut reader = child.stdout.take().ok_or(Error::EngineUnavailable)?;
        let transfer = async {
            let mut chunk = [0; 16 * 1024];
            loop {
                let count = reader.read(&mut chunk).await?;
                if count == 0 {
                    break;
                }
                receive(&chunk[..count])?;
            }
            if !child.wait().await?.success() {
                return Err(Error::EngineUnavailable);
            }
            Ok(())
        };
        let monitor = async {
            let mut poll = tokio::time::interval(Duration::from_millis(100));
            loop {
                poll.tick().await;
                self.disk.check_cache(8 * 1024 * 1024)?;
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(100), async {
            tokio::select! { result = transfer => result, result = monitor => result }
        })
        .await
        .map_err(|_| Error::EngineUnavailable)?;
        self.disk.check_cache(8 * 1024 * 1024)?;
        result
    }

    async fn change(
        &self,
        target: &Target<'_>,
        prior: uuid::Uuid,
        effect: Effect,
    ) -> Result<(), Error> {
        let containers = self.preceding_containers(target, prior, effect).await?;
        if effect != Effect::Start {
            return self.contain(target, prior, effect).await;
        }
        let org = target.execution.namespace();
        self.config.runc.verify().map_err(|_| Error::NoEffect)?;
        self.config.shim.verify().map_err(|_| Error::NoEffect)?;
        self.cgroups.prepare(target.root, target.execution)?;
        let mut containers = containers;
        // Stamp every engine object that can dispatch a task before releasing
        // any member. A crash or mixed stamp holds the entire replica.
        for container in &mut containers {
            self.mark(&org, target, container, "starting").await?;
        }
        for container in &containers {
            match self.prepare_task(target, &org, &container.id).await {
                Ok(()) => {}
                Err(Error::EngineRejected) => {
                    // The pinned shim returned a terminal create error. No
                    // task has been released. Clean the staged tasks, verify
                    // the execution is empty and restore the preceding stamp.
                    self.abort_start(target, prior, &org, &mut containers)
                        .await?;
                    return Err(Error::NoEffect);
                }
                Err(error) => return Err(error),
            }
        }
        for container in &containers {
            self.start_task(target, &org, &container.id).await?;
        }
        Ok(())
    }

    async fn abort_start(
        &self,
        target: &Target<'_>,
        prior: uuid::Uuid,
        org: &str,
        containers: &mut [w::Container],
    ) -> Result<(), Error> {
        for container in containers.iter() {
            if self
                .task(org, &container.id)
                .await?
                .is_some_and(|task| task.state == 2)
            {
                return Err(Error::EngineUnavailable);
            }
            self.stop_task(target, org, &container.id).await?;
        }
        if !self.cgroups.replica_empty(target.root, target.execution)? {
            return Err(Error::EngineUnavailable);
        }
        self.cgroups.remove(target.root, target.execution)?;
        let prepared = Target {
            stamp: prior,
            ..*target
        };
        for container in containers {
            self.mark(org, &prepared, container, "prepared").await?;
        }
        Ok(())
    }

    async fn preceding_containers(
        &self,
        target: &Target<'_>,
        prior: uuid::Uuid,
        effect: Effect,
    ) -> Result<Vec<w::Container>, Error> {
        let org = target.execution.namespace();
        require_predecessor(self.namespace(&org).await, |namespace| {
            Ok(Self::owns_namespace(target, namespace))
        })?;
        let mut containers = Vec::new();
        let prior = prior.to_string();
        for member in &target.spec.containers {
            let id = target.execution.object(&member.name);
            let container = require_predecessor(self.container(&org, &id).await, |container| {
                Ok(container.labels.get(STAMP) == Some(&prior)
                    && self.owns_container(
                        target,
                        member,
                        &id,
                        container,
                        effect == Effect::Start,
                    )?)
            })?;
            require_predecessor(self.snapshot(&org, &id).await, |snapshot| {
                Ok(Self::owns_snapshot(target, &id, snapshot))
            })?;
            containers.push(container);
        }
        Ok(containers)
    }

    async fn contain(
        &self,
        target: &Target<'_>,
        preceding: uuid::Uuid,
        effect: Effect,
    ) -> Result<(), Error> {
        let org = target.execution.namespace();
        let namespace = self.namespace(&org).await?;
        if namespace
            .as_ref()
            .is_some_and(|namespace| !Self::owns_namespace(target, namespace))
        {
            return Err(Error::EngineUnavailable);
        }
        let stamps = [preceding.to_string(), target.stamp.to_string()];
        let mut objects = Vec::new();
        for member in &target.spec.containers {
            let id = target.execution.object(&member.name);
            let container = self.container(&org, &id).await?;
            let snapshot = self.snapshot(&org, &id).await?;
            if let Some(container) = &container {
                if namespace.is_none()
                    || !self.owns_container(target, member, &id, container, false)?
                    || !container
                        .labels
                        .get(STAMP)
                        .is_some_and(|stamp| stamps.contains(stamp))
                {
                    return Err(Error::EngineUnavailable);
                }
            } else if self.task(&org, &id).await?.is_some() || !self.cgroup_empty(target, &id)? {
                return Err(Error::EngineUnavailable);
            }
            if snapshot.as_ref().is_some_and(|snapshot| {
                namespace.is_none() || !Self::owns_snapshot(target, &id, snapshot)
            }) {
                return Err(Error::EngineUnavailable);
            }
            objects.push((id, container, snapshot.is_some()));
        }

        for (id, container, _) in &mut objects {
            if let Some(container) = container {
                self.mark(&org, target, container, "stopping").await?;
                self.stop_task(target, &org, id).await?;
                self.mark(&org, target, container, "stopped").await?;
            }
        }
        if !self.cgroups.replica_empty(target.root, target.execution)? {
            return Err(Error::EngineUnavailable);
        }
        if effect == Effect::Destroy {
            for (id, container, snapshot) in &objects {
                if container.is_some() {
                    self.rpc::<w::Empty>(&org, w::CONTAINERS, "Delete", w::Name::from(id.as_str()))
                        .await?;
                }
                if *snapshot {
                    self.rpc::<w::Empty>(&org, w::SNAPSHOTS, "Remove", snapshot_key(id))
                        .await?;
                }
            }
        }
        // Re-read every member after the last mutation, including members
        // that had no container record at the start of recovery.
        for (id, _, _) in &objects {
            if self.task(&org, id).await?.is_some()
                || !self.cgroup_empty(target, id)?
                || (effect == Effect::Destroy
                    && (self.container(&org, id).await?.is_some()
                        || self.snapshot(&org, id).await?.is_some()))
            {
                return Err(Error::EngineUnavailable);
            }
        }
        self.cgroups.remove(target.root, target.execution)?;
        Ok(())
    }

    async fn mark(
        &self,
        org: &str,
        target: &Target<'_>,
        container: &mut w::Container,
        phase: &str,
    ) -> Result<(), Error> {
        container
            .labels
            .insert(STAMP.into(), target.stamp.to_string());
        container.labels.insert(PHASE.into(), phase.into());
        let reply = required(
            self.rpc::<w::ContainerReply>(
                org,
                w::CONTAINERS,
                "Update",
                w::ContainerUpdate {
                    container: Some(container.clone()),
                    mask: Some(w::FieldMask {
                        paths: vec!["labels".into()],
                    }),
                },
            )
            .await?,
        )?;
        if required(reply.container)?.labels != container.labels {
            return Err(Error::EngineUnavailable);
        }
        Ok(())
    }

    async fn prepare_task(&self, target: &Target<'_>, org: &str, id: &str) -> Result<(), Error> {
        if self.task(org, id).await?.is_some() || !self.cgroup_empty(target, id)? {
            return Err(Error::EngineUnavailable);
        }
        let rootfs = required(
            self.rpc::<w::Mounts>(org, w::SNAPSHOTS, "Mounts", snapshot_key(id))
                .await?,
        )?
        .mounts;
        if rootfs.is_empty() {
            return Err(Error::EngineUnavailable);
        }
        required(
            self.rpc::<w::Empty>(
                org,
                w::TASKS,
                "Create",
                w::TaskCreate {
                    container_id: id.into(),
                    rootfs,
                    stdin: String::new(),
                    stdout: String::new(),
                    stderr: String::new(),
                    options: Some(self.runc_options()?),
                    runtime_path: self.config.shim.path_string()?,
                },
            )
            .await?,
        )?;
        Ok(())
    }

    async fn start_task(&self, target: &Target<'_>, org: &str, id: &str) -> Result<(), Error> {
        required(
            self.rpc::<w::Empty>(org, w::TASKS, "Start", w::Name::from(id))
                .await?,
        )?;
        match required(self.task(org, id).await?)? {
            task if task.state == 2 && self.task_in_cgroup(target, id, task.pid)? => Ok(()),
            task if task.state == 3 && task.exited_at.is_some() => Ok(()),
            _ => Err(Error::EngineUnavailable),
        }
    }

    async fn stop_task(&self, target: &Target<'_>, org: &str, id: &str) -> Result<(), Error> {
        if let Some(task) = self.task(org, id).await? {
            if task.state != 3 {
                if !matches!(task.state, 1 | 2) || !self.task_in_cgroup(target, id, task.pid)? {
                    return Err(Error::EngineUnavailable);
                }
                let graceful = if task.state == 2 {
                    self.signal(org, id, 15, false).await?;
                    self.wait_stopped(org, id, Duration::from_secs(2)).await?
                } else {
                    false
                };
                if !graceful {
                    self.signal(org, id, 9, true).await?;
                    if !self.wait_stopped(org, id, Duration::from_secs(5)).await? {
                        return Err(Error::EngineUnavailable);
                    }
                }
            } else if task.exited_at.is_none() {
                return Err(Error::EngineUnavailable);
            }
            required(
                self.rpc::<w::Empty>(org, w::TASKS, "Delete", w::Name::from(id))
                    .await?,
            )?;
        }
        if self.task(org, id).await?.is_none() && self.cgroup_empty(target, id)? {
            Ok(())
        } else {
            Err(Error::EngineUnavailable)
        }
    }

    async fn signal(&self, org: &str, id: &str, signal: u32, all: bool) -> Result<(), Error> {
        let result = self
            .rpc::<w::Empty>(
                org,
                w::TASKS,
                "Kill",
                w::Kill {
                    container_id: id.into(),
                    signal,
                    all,
                },
            )
            .await;
        if result.is_err() && self.task(org, id).await?.is_none_or(|task| task.state != 3) {
            return Err(Error::EngineUnavailable);
        }
        Ok(())
    }

    async fn wait_stopped(&self, org: &str, id: &str, budget: Duration) -> Result<bool, Error> {
        let wait = async {
            let mut poll = tokio::time::interval(Duration::from_millis(25));
            loop {
                poll.tick().await;
                if required(self.task(org, id).await?)?.state == 3 {
                    return Ok(true);
                }
            }
        };
        match tokio::time::timeout(budget, wait).await {
            Ok(result) => result,
            Err(_) => Ok(false),
        }
    }
}
