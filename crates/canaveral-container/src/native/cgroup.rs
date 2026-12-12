use crate::{Error, Execution, Limits};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const CGROUP2: u32 = 0x6367_7270;
const UNIFIED: &str = "/sys/fs/cgroup";
pub(super) const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

/// Members that could still have been killed by a particular containment
/// request. A missing replica entry supplies no natural-exit evidence.
#[derive(Default)]
pub struct ExitCutoffs(BTreeMap<String, BTreeSet<String>>);

impl ExitCutoffs {
    pub(super) fn record(&mut self, replica: String, live: Option<BTreeSet<String>>) {
        if let Some(live) = live {
            self.0.insert(replica, live);
        }
    }

    pub(crate) fn live_members(
        &self,
        root: Uuid,
        execution: Execution,
    ) -> Option<&BTreeSet<String>> {
        self.0.get(&Cgroups::replica(root, execution))
    }
}

/// An empty, separately delegated cgroup outside the engine and daemon's
/// own service cgroups. The adapter applies the aggregate workload budget.
pub struct CgroupBudget {
    pub parent: PathBuf,
    pub limits: Limits,
}

impl CgroupBudget {
    /// Contain surviving workloads in this executor's exclusively delegated
    /// subtree before contacting the engine or replaying its journal.
    pub fn contain_on_restart(&self) -> Result<ExitCutoffs, Error> {
        let groups = Cgroups::open(self)?;
        let mut failed = false;
        let mut replicas = Vec::new();
        let mut cutoffs = ExitCutoffs::default();
        for entry in fs::Dir::read_from(&groups.parent)? {
            let Ok(entry) = entry else {
                failed = true;
                continue;
            };
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let Some(digest) = name.strip_prefix("r-") else {
                continue;
            };
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                continue;
            }
            match open(&groups.parent, name) {
                Ok(Some(group)) => {
                    // Apply both writes even if freeze reports an error.
                    // Continue across groups so one failure cannot leave
                    // another replica running.
                    let (result, live) = contain_with_exit_cutoff(&group);
                    failed |= result.is_err();
                    cutoffs.record(name.to_owned(), live);
                    replicas.push(name.to_owned());
                }
                Ok(None) => {}
                Err(_) => failed = true,
            }
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            // Keep only paths between passes. Opening all cgroups at once
            // could exhaust descriptors and leave subsequent replicas running.
            replicas.retain(|name| match open(&groups.parent, name) {
                Ok(Some(group)) if matches!(frozen_and_empty(&group), Ok(true)) => false,
                Ok(Some(group)) => {
                    let _ = write(&group, "cgroup.kill", "1");
                    true
                }
                Ok(None) => false,
                Err(_) => true,
            });
            if replicas.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if failed || !replicas.is_empty() {
            return Err(Error::EngineUnavailable);
        }
        Ok(cutoffs)
    }
}

pub(super) fn frozen_and_empty(group: &File) -> Result<bool, Error> {
    let events = read(group, "cgroup.events")?;
    Ok(events.lines().any(|line| line == "frozen 1")
        && events.lines().any(|line| line == "populated 0"))
}

fn request_containment(group: &File) -> Result<(), Error> {
    let frozen = write(group, "cgroup.freeze", "1");
    let killed = write(group, "cgroup.kill", "1");
    frozen.and(killed)
}

/// Request containment regardless of whether an exit cutoff can be sampled.
pub(super) fn contain_with_exit_cutoff(
    group: &File,
) -> (Result<(), Error>, Option<BTreeSet<String>>) {
    let first = read(group, "cgroup.freeze").is_ok_and(|value| value.trim() == "0");
    let frozen = write(group, "cgroup.freeze", "1");
    let live = if first && frozen.is_ok() {
        live_members(group).ok()
    } else {
        None
    };
    let killed = write(group, "cgroup.kill", "1");
    (frozen.and(killed), live)
}

fn live_members(group: &File) -> Result<BTreeSet<String>, Error> {
    let mut live = BTreeSet::new();
    for entry in fs::Dir::read_from(group)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| Error::EngineUnavailable)?;
        if !name.starts_with("cnv-") {
            continue;
        }
        if let Some(member) = open(group, name)? {
            if !empty(&member)? {
                live.insert(name.to_owned());
            }
        }
    }
    Ok(live)
}

pub(super) struct Cgroups {
    pub hierarchy: File,
    parent: File,
    parent_name: String,
    budget: Limits,
}

impl Cgroups {
    pub(super) fn open(config: &CgroupBudget) -> Result<Self, Error> {
        let hierarchy = File::from(fs::open(UNIFIED, DIRECTORY, Mode::empty())?);
        if fs::fstatfs(&hierarchy)?.f_type as u32 != CGROUP2
            || config.parent.parent() != Some(Path::new(UNIFIED))
            || !config.limits.valid()
        {
            return Err(Error::PrivateDirectory);
        }
        let name = config
            .parent
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::PrivateDirectory)?;
        if !name.starts_with("canaveral-")
            || name.len() > 63
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(Error::PrivateDirectory);
        }
        let parent = File::from(fs::openat(&hierarchy, name, DIRECTORY, Mode::empty())?);
        if fs::fstatfs(&parent)?.f_type as u32 != CGROUP2
            || parent.metadata()?.uid() != 0
            || parent.metadata()?.mode() & 0o022 != 0
            || !read(&parent, "cgroup.procs")?.trim().is_empty()
        {
            return Err(Error::PrivateDirectory);
        }
        let groups = Self {
            hierarchy,
            parent,
            parent_name: name.into(),
            budget: config.limits,
        };
        groups.require_outside("self")?;
        Ok(groups)
    }

    pub(super) fn configure(&self) -> Result<(), Error> {
        // The socket peer has been checked before applying aggregate limits.
        for (file, value) in self.limits() {
            write(&self.parent, file, &value)?;
        }
        enable(&self.parent)?;
        self.verify()
    }

    fn limits(&self) -> [(&'static str, String); 4] {
        [
            (
                "cpu.max",
                format!("{} 100000", u64::from(self.budget.cpu_millis) * 100),
            ),
            ("memory.max", self.budget.memory_bytes.to_string()),
            ("memory.swap.max", "0".into()),
            ("pids.max", self.budget.processes.to_string()),
        ]
    }

    pub(super) fn verify(&self) -> Result<(), Error> {
        let named = File::from(fs::openat(
            &self.hierarchy,
            self.parent_name.as_str(),
            DIRECTORY,
            Mode::empty(),
        )?);
        let attrs = named.metadata()?;
        let original = self.parent.metadata()?;
        if (attrs.dev(), attrs.ino()) != (original.dev(), original.ino()) {
            return Err(Error::EngineUnavailable);
        }
        for (file, value) in self.limits() {
            if read(&self.parent, file)?.trim() != value {
                return Err(Error::EngineUnavailable);
            }
        }
        Ok(())
    }

    pub(super) fn require_outside(&self, pid: &str) -> Result<(), Error> {
        let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        if outside_parent(&membership, &self.parent_name) {
            Ok(())
        } else {
            Err(Error::EngineUnavailable)
        }
    }

    pub(super) fn replica(root: Uuid, execution: Execution) -> String {
        let mut hash = Sha256::new();
        hash.update(root.as_bytes());
        hash.update(execution.owner());
        format!("r-{:x}", hash.finalize())
    }

    pub(super) fn prepare(&self, root: Uuid, execution: Execution) -> Result<File, Error> {
        self.verify()?;
        let name = Self::replica(root, execution);
        let replica = open_for_prepare(&self.parent, &name)?;
        enable(&replica)?;
        Ok(replica)
    }

    pub(super) fn remove(&self, root: Uuid, execution: Execution) -> Result<(), Error> {
        self.verify()?;
        let name = Self::replica(root, execution);
        match fs::unlinkat(&self.parent, name.as_str(), AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        if open(&self.parent, &name)?.is_some() {
            return Err(Error::EngineUnavailable);
        }
        Ok(())
    }

    pub(super) fn oci_path(&self, root: Uuid, execution: Execution, object: &str) -> String {
        format!(
            "/{}/{}/{object}",
            self.parent_name,
            Self::replica(root, execution)
        )
    }

    pub(super) fn member(
        &self,
        root: Uuid,
        execution: Execution,
        object: &str,
    ) -> Result<Option<File>, Error> {
        self.verify()?;
        let Some(replica) = open(&self.parent, &Self::replica(root, execution))? else {
            return Ok(None);
        };
        open(&replica, object)
    }

    pub(super) fn replica_empty(&self, root: Uuid, execution: Execution) -> Result<bool, Error> {
        self.verify()?;
        open(&self.parent, &Self::replica(root, execution))?.map_or(Ok(true), |group| empty(&group))
    }

    pub(super) fn containment_confirmed(
        &self,
        root: Uuid,
        execution: Execution,
    ) -> Result<bool, Error> {
        self.verify()?;
        let Some(group) = open(&self.parent, &Self::replica(root, execution))? else {
            return Ok(true);
        };
        // The kernel applies freeze asynchronously. Let it settle before
        // cleanup consumes the prepared task inventory.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if frozen_and_empty(&group)? {
                return Ok(true);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    pub(super) fn owns_replica(
        &self,
        root: Uuid,
        execution: Execution,
        group: &File,
    ) -> Result<bool, Error> {
        self.verify()?;
        let Some(named) = open(&self.parent, &Self::replica(root, execution))? else {
            return Ok(false);
        };
        let (actual, expected) = (named.metadata()?, group.metadata()?);
        Ok((actual.dev(), actual.ino()) == (expected.dev(), expected.ino()))
    }

    pub(super) fn fence_replica(&self, root: Uuid, execution: Execution) -> Result<(), Error> {
        self.verify()?;
        if let Some(group) = open(&self.parent, &Self::replica(root, execution))? {
            request_containment(&group)?;
        }
        Ok(())
    }
}

fn open_for_prepare(parent: &File, name: &str) -> Result<File, Error> {
    let existing = match fs::mkdirat(parent, name, Mode::RWXU) {
        Ok(()) => false,
        Err(Errno::EXIST) => true,
        Err(error) => return Err(error.into()),
    };
    let replica = File::from(fs::openat(parent, name, DIRECTORY, Mode::empty())?);
    if existing && !empty(&replica)? {
        return Err(Error::EngineUnavailable);
    }
    Ok(replica)
}

fn outside_parent(membership: &str, parent: &str) -> bool {
    membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .is_some_and(|path| path.split('/').next() != Some(parent))
}

pub(super) fn empty(group: &File) -> Result<bool, Error> {
    match read(group, "cgroup.events")?
        .lines()
        .find(|line| line.starts_with("populated "))
    {
        Some("populated 0") => Ok(true),
        Some("populated 1") => Ok(false),
        _ => Err(Error::EngineUnavailable),
    }
}

#[cfg(test)]
#[test]
fn service_must_be_outside_workload_subtree() {
    assert!(outside_parent(
        "0::/system.slice/containerd.service",
        "canaveral-fixture"
    ));
    assert!(outside_parent(
        "0::/canaveral-fixture-extra",
        "canaveral-fixture"
    ));
    assert!(!outside_parent(
        "0::/canaveral-fixture",
        "canaveral-fixture"
    ));
    assert!(!outside_parent(
        "0::/canaveral-fixture/replica/sibling",
        "canaveral-fixture"
    ));
    assert!(!outside_parent("2:pids:/", "canaveral-fixture"));
}

#[cfg(test)]
#[test]
fn prepare_reuses_only_an_empty_replica_directory() {
    let dir = tempfile::tempdir().unwrap();
    let parent = File::open(dir.path()).unwrap();
    assert!(open_for_prepare(&parent, "replica").is_ok());

    let events = dir.path().join("replica/cgroup.events");
    std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
    assert!(open_for_prepare(&parent, "replica").is_ok());
    std::fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
    assert!(matches!(
        open_for_prepare(&parent, "replica"),
        Err(Error::EngineUnavailable)
    ));
    std::fs::remove_file(events).unwrap();
    assert!(open_for_prepare(&parent, "replica").is_err());
    std::fs::write(dir.path().join("replica/cgroup.events"), "populated 0\n").unwrap();
    std::os::unix::fs::symlink("replica", dir.path().join("link")).unwrap();
    assert!(open_for_prepare(&parent, "link").is_err());
    std::fs::write(dir.path().join("file"), "").unwrap();
    assert!(open_for_prepare(&parent, "file").is_err());
}

#[test]
fn containment_requests_kill_even_when_freeze_fails() {
    let directory = tempfile::tempdir().unwrap();
    let group = File::open(directory.path()).unwrap();
    let kill = directory.path().join("cgroup.kill");
    std::fs::write(&kill, "0").unwrap();
    assert!(request_containment(&group).is_err());
    assert_eq!(std::fs::read_to_string(kill).unwrap(), "1");

    std::fs::write(directory.path().join("cgroup.freeze"), "0").unwrap();
    for (name, value) in [
        ("cnv-natural", "populated 0"),
        ("cnv-killed", "populated 1"),
    ] {
        let member = directory.path().join(name);
        std::fs::create_dir(&member).unwrap();
        std::fs::write(member.join("cgroup.events"), value).unwrap();
    }
    let (result, live) = contain_with_exit_cutoff(&group);
    result.unwrap();
    assert_eq!(live.unwrap(), BTreeSet::from(["cnv-killed".to_owned()]));
    // Replaying the fence cannot classify already killed members as natural.
    let (result, live) = contain_with_exit_cutoff(&group);
    result.unwrap();
    assert!(live.is_none());
}

fn open(parent: &File, name: &str) -> Result<Option<File>, Error> {
    match fs::openat(parent, name, DIRECTORY, Mode::empty()) {
        Ok(file) => Ok(Some(File::from(file))),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(std::io::Error::from(error).into()),
    }
}

fn enable(parent: &File) -> Result<(), Error> {
    write(parent, "cgroup.subtree_control", "+cpu +memory +pids")?;
    let actual = read(parent, "cgroup.subtree_control")?;
    if ["cpu", "memory", "pids"]
        .into_iter()
        .all(|controller| actual.split_whitespace().any(|value| value == controller))
    {
        Ok(())
    } else {
        Err(Error::EngineUnavailable)
    }
}

pub(super) fn read(directory: &File, path: &str) -> Result<String, Error> {
    let file = File::from(fs::openat(
        directory,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let mut value = String::new();
    file.take(4096).read_to_string(&mut value)?;
    Ok(value)
}

pub(super) fn write(directory: &File, path: &str, value: &str) -> Result<(), Error> {
    let mut file = File::from(fs::openat(
        directory,
        path,
        OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    file.write_all(value.as_bytes())?;
    Ok(())
}
