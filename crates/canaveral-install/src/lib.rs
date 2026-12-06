#![forbid(unsafe_code)]

//! Install the running Canaveral binary as a single-node system service.

mod account;
#[cfg(any(unix, test))]
mod directory_plist;
mod host;
mod layout;
mod ledger;
mod service;

#[cfg(unix)]
pub use host::NativeHost;
pub use host::{Entry, Host, Kind, Output};
pub use layout::{Layout, Platform, SETUP_FILE};
pub use semver::Version;

use account::Account;
use host::{parent, MAX_BINARY, ROOT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, io, path::PathBuf};

const SCHEMA: u32 = 1;
const DOCUMENT_LIMIT: usize = 64 * 1024;
const CONFIG: &[u8] = b"{}\n";

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Unsupported,
    RootRequired,
    Busy,
    Io(io::Error),
    Invalid(&'static str),
    Foreign(String),
    Command(String),
    Downgrade,
    VersionConflict,
    StateFormatChange,
    ConfirmationRequired,
    Unhealthy,
    RolledBack,
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => out.write_str("system installation requires Linux with systemd or an Apple silicon Mac and writable installation paths"),
            Self::RootRequired => out.write_str("run the service installer as root"),
            Self::Busy => out.write_str("another installer operation is in progress"),
            Self::Io(error) => write!(out, "installer filesystem operation failed: {error}"),
            Self::Invalid(message) => out.write_str(message),
            Self::Foreign(path) => write!(out, "refusing to alter unowned or modified resource {path}"),
            Self::Command(command) => write!(out, "installer command failed: {command}"),
            Self::Downgrade => out.write_str("an installed newer release cannot be downgraded"),
            Self::StateFormatChange => out.write_str("state-format version differs or is unavailable; an upgrade requires --allow-state-format-change"),
            Self::VersionConflict => out.write_str("the installed release has this version with a different binary"),
            Self::ConfirmationRequired => out.write_str("purge requires the current installation name in an interactive terminal or explicit deletion without confirmation"),
            Self::Unhealthy => out.write_str("the service did not pass its local health check"),
            Self::RolledBack => out.write_str("the upgrade failed and the previous service was restored"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallChange {
    Installed,
    Repaired,
    Upgraded,
    Verified,
}

#[derive(Debug)]
pub struct InstallReport {
    pub change: InstallChange,
    /// Path only. The installer does not read or return the credential.
    pub setup_credential_file: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Removal {
    KeepState,
    ConfirmName,
    DeleteAllState,
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Release {
    version: String,
    binary_sha256: String,
    definition_sha256: String,
    #[serde(default)]
    state_format: Option<u32>,
}

impl Release {
    fn version(&self) -> Result<Version> {
        Version::parse(&self.version)
            .map_err(|_| Error::Invalid("invalid release version in installer manifest"))
    }
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Paths {
    binary: String,
    service_definition: String,
    config: String,
    state: String,
    runtime: String,
    logs: Option<String>,
    account: String,
    service: String,
    enablement: Option<String>,
    rollback_assets: String,
}

impl From<Layout> for Paths {
    fn from(layout: Layout) -> Self {
        Self {
            binary: layout.binary.into(),
            service_definition: layout.definition.into(),
            config: layout.config.into(),
            state: layout.state.into(),
            runtime: layout.runtime.into(),
            logs: layout.logs.map(str::to_owned),
            account: layout.account.into(),
            service: layout.service.into(),
            enablement: (layout.platform == Platform::Linux).then(|| layout::ENABLED.into()),
            rollback_assets: layout.assets.into(),
        }
    }
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    installer_version: String,
    paths: Paths,
    config_sha256: String,
    account: Account,
    account_sha256: String,
    release: Option<Release>,
    active: bool,
    enable_parent_owned: bool,
    blobs: Vec<String>,
    cleanup: bool,
    operation: Option<Operation>,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Install {
        target: Release,
        phase: Phase,
    },
    Remove {
        purge: bool,
        interrupted_target: Option<Release>,
    },
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepare,
    Start,
    Restore,
    RestoreStart,
}

/// Install, repair or upgrade the current executable as the platform service.
/// Use the daemon package's release version here.
pub fn install_current(version: &str) -> Result<InstallReport> {
    install_current_with_options(version, InstallOptions::default())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct InstallOptions {
    /// Allow a new release to change the database format without a state backup.
    pub allow_state_format_change: bool,
}

pub fn install_current_with_options(
    version: &str,
    options: InstallOptions,
) -> Result<InstallReport> {
    let platform = Platform::native()?;
    #[cfg(unix)]
    return Installer::new(&NativeHost::new()?, platform).install_with_options(version, options);
    #[cfg(not(unix))]
    {
        let _ = (platform, version, options);
        Err(Error::Unsupported)
    }
}

/// Stop and remove the installed service. The default removal keeps state.
pub fn uninstall_current(removal: Removal) -> Result<()> {
    let platform = Platform::native()?;
    #[cfg(unix)]
    return Installer::new(&NativeHost::new()?, platform).uninstall(removal);
    #[cfg(not(unix))]
    {
        let _ = (platform, removal);
        Err(Error::Unsupported)
    }
}

/// Installs against an explicit operating-system boundary for fixtures and integration.
pub struct Installer<'a, H: Host> {
    host: &'a H,
    layout: Layout,
}

impl<'a, H: Host> Installer<'a, H> {
    pub fn new(host: &'a H, platform: Platform) -> Self {
        Self {
            host,
            layout: platform.layout(),
        }
    }

    pub fn install(&self, version: &str) -> Result<InstallReport> {
        self.install_with_options(version, InstallOptions::default())
    }

    pub fn install_with_options(
        &self,
        version: &str,
        options: InstallOptions,
    ) -> Result<InstallReport> {
        let version = Version::parse(version)
            .map_err(|_| Error::Invalid("expected a semantic release version"))?;
        let _lock = self.lock(true)?;
        self.recover_scratch()?;
        let manifest = match self.load()? {
            Some(mut manifest) => {
                self.finish_cleanup(&mut manifest)?;
                match manifest.operation.clone() {
                    Some(Operation::Install { .. }) => {
                        let outcome = self.resume_install(&mut manifest)?;
                        if manifest
                            .release
                            .as_ref()
                            .is_some_and(|release| release.version == version.to_string())
                        {
                            if let Some(release) = manifest.release.as_ref() {
                                if hash(&self.host.source_image()?) != release.binary_sha256 {
                                    return Err(Error::VersionConflict);
                                }
                            }
                            return self.report(&manifest, outcome);
                        }
                    }
                    Some(Operation::Remove {
                        purge,
                        interrupted_target,
                    }) => {
                        self.resume_remove(&mut manifest, purge, interrupted_target.as_ref())?;
                        if purge {
                            return self.install_unlocked(version, None, options);
                        }
                    }
                    None => {}
                }
                Some(manifest)
            }
            None => None,
        };
        self.install_unlocked(version, manifest, options)
    }

    fn install_unlocked(
        &self,
        version: Version,
        manifest: Option<Manifest>,
        options: InstallOptions,
    ) -> Result<InstallReport> {
        let active = manifest.as_ref().is_some_and(|data| data.active);
        if let Some(data) = &manifest {
            self.check(data, None, false)?;
        } else {
            self.check_unclaimed()?;
        }
        let binary = self.host.source_image()?;
        if binary.is_empty() || binary.len() > MAX_BINARY {
            return Err(Error::Invalid("invalid running daemon image size"));
        }
        let definition = self.layout.definition();
        let target = Release {
            version: version.to_string(),
            binary_sha256: hash(&binary),
            definition_sha256: hash(definition.as_bytes()),
            state_format: self.host.state_format(None),
        };
        if let Some((data, current)) = manifest
            .as_ref()
            .and_then(|data| data.release.as_ref().map(|release| (data, release)))
        {
            match version.cmp_precedence(&current.version()?) {
                std::cmp::Ordering::Less => return Err(Error::Downgrade),
                std::cmp::Ordering::Equal if target.binary_sha256 != current.binary_sha256 => {
                    return Err(Error::VersionConflict);
                }
                _ => {}
            }
            if version.cmp_precedence(&current.version()?).is_gt()
                && !options.allow_state_format_change
            {
                let previous_format = current.state_format.or_else(|| {
                    if active && data.account.uid != 0 && data.account.gid != 0 {
                        self.host
                            .state_format(Some((self.layout.binary, data.account.owner())))
                    } else {
                        None
                    }
                });
                if previous_format.is_none() || previous_format != target.state_format {
                    return Err(Error::StateFormatChange);
                }
            }
            if active
                && current == &target
                && self
                    .host
                    .entry(&self.asset(&current.binary_sha256))?
                    .is_some()
                && self
                    .host
                    .entry(&self.asset(&current.definition_sha256))?
                    .is_some()
                && self.files_present()?
                && service::healthy(self.host, self.layout, data.account.owner())?
                && service::inspect(self.host, self.layout, true)?.enabled
            {
                return self.report(
                    manifest.as_ref().expect("active manifest"),
                    InstallChange::Verified,
                );
            }
        }
        let mut manifest = match manifest {
            Some(manifest) => manifest,
            None => {
                let account = account::plan(self.host, self.layout)?;
                let manifest = Manifest {
                    schema: SCHEMA,
                    installer_version: env!("CARGO_PKG_VERSION").into(),
                    paths: self.layout.into(),
                    config_sha256: hash(CONFIG),
                    account_sha256: account_hash(&account)?,
                    account,
                    release: None,
                    active: false,
                    enable_parent_owned: self.layout.platform == Platform::Linux
                        && self.host.entry(parent(layout::ENABLED))?.is_none(),
                    blobs: Vec::new(),
                    cleanup: false,
                    operation: None,
                };
                self.claim_scratch()?;
                self.save(&manifest)?;
                manifest
            }
        };

        self.ensure_dir(self.layout.assets, 0o700, ROOT)?;
        if self.layout.platform == Platform::Linux
            && self.host.entry(parent(layout::ENABLED))?.is_none()
        {
            manifest.enable_parent_owned = true;
        }
        for digest in [&target.binary_sha256, &target.definition_sha256] {
            if !manifest.blobs.contains(digest) {
                manifest.blobs.push(digest.clone());
            }
        }
        self.save(&manifest)?;
        self.stage(&target.binary_sha256, &binary)?;
        self.stage(&target.definition_sha256, definition.as_bytes())?;
        if let Some(previous) = manifest.release.as_ref().filter(|_| manifest.active) {
            self.ensure_backup(&previous.binary_sha256, self.layout.binary)?;
            self.ensure_backup(&previous.definition_sha256, self.layout.definition)?;
        }
        manifest.operation = Some(Operation::Install {
            target,
            phase: Phase::Prepare,
        });
        self.save(&manifest)?;
        let change = self.resume_install(&mut manifest)?;
        self.report(&manifest, change)
    }

    /// The purge decision is persisted before any service or filesystem mutation.
    /// A retry resumes an already authorized purge.
    pub fn uninstall(&self, removal: Removal) -> Result<()> {
        let _lock = self.lock(false)?;
        self.recover_scratch()?;
        let Some(mut manifest) = self.load()? else {
            self.check_unclaimed()?;
            self.release_scratch()?;
            return Ok(());
        };
        self.finish_cleanup(&mut manifest)?;
        let interrupted_target = match manifest.operation.clone() {
            Some(Operation::Remove {
                purge,
                interrupted_target,
            }) => {
                self.resume_remove(&mut manifest, purge, interrupted_target.as_ref())?;
                if purge || removal == Removal::KeepState {
                    return Ok(());
                }
                None
            }
            Some(Operation::Install { target, .. }) => Some(target),
            None => None,
        };
        self.check(
            &manifest,
            interrupted_target.as_ref(),
            manifest.operation.is_some(),
        )?;
        if removal == Removal::ConfirmName {
            if self.host.entry(self.layout.binary)?.is_none() {
                return Err(Error::ConfirmationRequired);
            }
            let status = service::local_status(
                self.host,
                self.layout,
                manifest.account.owner(),
                service::STATUS_TIMEOUT,
            )?;
            let name = status
                .installation_name
                .filter(|_| status.daemon_running && status.raft_running)
                .ok_or(Error::ConfirmationRequired)?;
            if !self.host.confirm(&name)? {
                return Err(Error::ConfirmationRequired);
            }
            // Avoid confirming a stale name if it changed while the prompt was open.
            let status = service::local_status(
                self.host,
                self.layout,
                manifest.account.owner(),
                service::STATUS_TIMEOUT,
            )?;
            if !status.daemon_running
                || !status.raft_running
                || status.installation_name.as_deref() != Some(&name)
            {
                return Err(Error::ConfirmationRequired);
            }
        }
        let purge = removal != Removal::KeepState;
        manifest.operation = Some(Operation::Remove {
            purge,
            interrupted_target: interrupted_target.clone(),
        });
        self.save(&manifest)?;
        self.resume_remove(&mut manifest, purge, interrupted_target.as_ref())
    }

    fn lock(&self, install: bool) -> Result<H::Lock> {
        self.host.preflight(self.layout, install)?;
        if self.host.entry(self.layout.manifest)?.is_none() && !self.owns_scratch()? {
            self.check_unclaimed()?;
        }
        let directory = format!(
            "{}/.canaveral-core-installer-lock",
            parent(self.layout.manifest)
        );
        self.host.lock(&directory)
    }

    fn report(&self, manifest: &Manifest, change: InstallChange) -> Result<InstallReport> {
        let setup_credential_file = self
            .host
            .setup_file(self.layout, manifest.account.owner())?
            .then(|| PathBuf::from(self.layout.state).join(SETUP_FILE));
        Ok(InstallReport {
            change,
            setup_credential_file,
        })
    }

    fn resume_install(&self, manifest: &mut Manifest) -> Result<InstallChange> {
        let Some(Operation::Install { target, phase }) = manifest.operation.clone() else {
            return Err(Error::Invalid("missing install journal operation"));
        };
        let current = manifest.release.clone().filter(|_| manifest.active);
        self.check(manifest, Some(&target), true)?;
        if matches!(phase, Phase::Prepare) {
            let must_stop = current.as_ref() != Some(&target) || !self.files_present()?;
            if must_stop {
                service::stop(self.host, self.layout)?;
            }
            self.prepare(manifest, &target)?;
            self.set_phase(manifest, target.clone(), Phase::Start)?;
        }
        if matches!(phase, Phase::Prepare | Phase::Start) {
            let result = service::start(self.host, self.layout).and_then(|()| {
                service::wait_healthy(self.host, self.layout, manifest.account.owner())
            });
            if let Err(error) = result {
                // A failed probe is an upgrade failure. Transport/filesystem
                // errors leave intent in place so a rerun can observe the effect.
                let activation_failed = matches!(
                    error,
                    Error::Command(_) | Error::Invalid(_) | Error::Unhealthy
                );
                if activation_failed && current.as_ref().is_some_and(|current| current != &target) {
                    self.set_phase(manifest, target.clone(), Phase::Restore)?;
                } else {
                    if activation_failed && current.is_none() {
                        manifest.operation = Some(Operation::Remove {
                            purge: false,
                            interrupted_target: Some(target.clone()),
                        });
                        self.save(manifest)?;
                        self.resume_remove(manifest, false, Some(&target))?;
                    }
                    return Err(error);
                }
            } else {
                let change = match current {
                    None => InstallChange::Installed,
                    Some(current) if current == target => InstallChange::Repaired,
                    Some(_) => InstallChange::Upgraded,
                };
                manifest.active = true;
                manifest.release = Some(target);
                manifest.operation = None;
                manifest.cleanup = true;
                self.save(manifest)?;
                self.finish_cleanup(manifest)?;
                return Ok(change);
            }
        }
        let previous = current.ok_or(Error::Invalid("rollback has no previous release"))?;
        if !matches!(phase, Phase::RestoreStart) {
            service::stop(self.host, self.layout)?;
            self.prepare(manifest, &previous)?;
            self.set_phase(manifest, target, Phase::RestoreStart)?;
        }
        service::start(self.host, self.layout)?;
        service::wait_healthy(self.host, self.layout, manifest.account.owner())?;
        manifest.operation = None;
        manifest.cleanup = true;
        self.save(manifest)?;
        self.finish_cleanup(manifest)?;
        Err(Error::RolledBack)
    }

    fn set_phase(&self, manifest: &mut Manifest, target: Release, phase: Phase) -> Result<()> {
        manifest.operation = Some(Operation::Install { target, phase });
        self.save(manifest)
    }

    fn prepare(&self, manifest: &Manifest, release: &Release) -> Result<()> {
        account::create(self.host, self.layout, &manifest.account)?;
        self.ensure_dir(parent(self.layout.binary), 0o755, ROOT)?;
        self.ensure_dir(parent(self.layout.config), 0o755, ROOT)?;
        self.ensure_dir(self.layout.state, 0o700, manifest.account.owner())?;
        if self.layout.platform == Platform::MacOs {
            self.ensure_dir(self.layout.runtime, 0o700, manifest.account.owner())?;
        }
        if let Some(logs) = self.layout.logs {
            self.ensure_dir(logs, 0o700, manifest.account.owner())?;
        }
        self.put(self.layout.config, CONFIG, 0o644)?;
        let bytes = self.blob(&release.binary_sha256)?;
        self.put(self.layout.binary, &bytes, 0o755)?;
        let bytes = self.blob(&release.definition_sha256)?;
        self.put(self.layout.definition, &bytes, 0o644)?;
        Ok(())
    }

    fn resume_remove(
        &self,
        manifest: &mut Manifest,
        purge: bool,
        target: Option<&Release>,
    ) -> Result<()> {
        self.check(manifest, target, true)?;
        service::stop(self.host, self.layout)?;
        service::disable(self.host, self.layout)?;
        if manifest.enable_parent_owned {
            self.remove_empty(parent(layout::ENABLED))?;
        }
        self.host.remove_file(self.layout.definition)?;
        service::reload(self.host, self.layout)?;
        self.host.remove_file(self.layout.binary)?;
        if let Some(logs) = self.layout.logs {
            self.host.remove_directory(logs, true)?;
        }
        if self.layout.platform == Platform::Linux {
            self.remove_empty(parent(self.layout.binary))?;
        }
        self.prune_assets(manifest, None)?;
        self.remove_empty(self.layout.assets)?;
        if purge {
            self.host.remove_file(self.layout.config)?;
            self.host.remove_directory(self.layout.runtime, true)?;
            self.host.remove_directory(self.layout.state, true)?;
            self.remove_empty(parent(self.layout.config))?;
            account::remove(self.host, self.layout, &manifest.account)?;
            self.host.remove_file(self.layout.manifest)?;
            self.release_scratch()?;
        } else {
            manifest.active = false;
            manifest.enable_parent_owned = false;
            manifest.blobs.clear();
            manifest.operation = None;
            self.save(manifest)?;
        }
        Ok(())
    }

    fn remove_empty(&self, path: &str) -> Result<()> {
        if self.host.entry(path)?.is_some() && self.host.children(path)?.is_empty() {
            self.host.remove_directory(path, false)?;
        }
        Ok(())
    }

    fn files_present(&self) -> Result<bool> {
        for path in [
            self.layout.binary,
            self.layout.definition,
            self.layout.config,
            self.layout.state,
        ] {
            if self.host.entry(path)?.is_none() {
                return Ok(false);
            }
        }
        if self.layout.platform == Platform::MacOs
            && self.host.entry(self.layout.runtime)?.is_none()
        {
            return Ok(false);
        }
        if let Some(logs) = self.layout.logs {
            return Ok(self.host.entry(logs)?.is_some());
        }
        Ok(true)
    }

    fn check_unclaimed(&self) -> Result<()> {
        for path in [
            parent(self.layout.binary),
            parent(self.layout.config),
            self.layout.definition,
            self.layout.state,
            self.layout.runtime,
            self.layout.assets,
        ] {
            if self.host.entry(path)?.is_some() {
                return Err(Error::Foreign(path.into()));
            }
        }
        account::refuse_existing(self.host, self.layout)?;
        service::inspect(self.host, self.layout, false)?;
        Ok(())
    }

    fn check(&self, manifest: &Manifest, target: Option<&Release>, recovering: bool) -> Result<()> {
        let current = manifest.release.as_ref().filter(|_| manifest.active);
        account::check(self.host, self.layout, &manifest.account, !manifest.active)?;
        for path in [parent(self.layout.binary), parent(self.layout.config)] {
            self.check_dir(path, 0o755, ROOT, recovering)?;
        }
        self.check_dir(
            self.layout.state,
            0o700,
            manifest.account.owner(),
            recovering,
        )?;
        self.check_dir(
            self.layout.runtime,
            0o700,
            manifest.account.owner(),
            recovering && self.layout.platform == Platform::MacOs,
        )?;
        if let Some(logs) = self.layout.logs {
            self.check_dir(logs, 0o700, manifest.account.owner(), recovering)?;
        }
        if manifest.enable_parent_owned {
            self.check_dir(parent(layout::ENABLED), 0o755, ROOT, false)?;
        }
        self.check_managed_directories()?;
        self.check_dir(self.layout.assets, 0o700, ROOT, false)?;
        self.check_assets(manifest)?;
        self.check_file(self.layout.config, 0o644, [&manifest.config_sha256[..]])?;
        self.check_file(
            self.layout.binary,
            0o755,
            [current, target]
                .into_iter()
                .flatten()
                .map(|r| r.binary_sha256.as_str()),
        )?;
        self.check_file(
            self.layout.definition,
            0o644,
            [current, target]
                .into_iter()
                .flatten()
                .map(|r| r.definition_sha256.as_str()),
        )?;
        service::inspect(
            self.host,
            self.layout,
            current.is_some() || target.is_some(),
        )?;
        Ok(())
    }

    fn check_managed_directories(&self) -> Result<()> {
        let paths = [
            self.layout.binary,
            self.layout.config,
            self.layout.state,
            self.layout.runtime,
        ];
        for directory in [parent(self.layout.binary), parent(self.layout.config)] {
            for name in self.host.children(directory)? {
                let child = format!("{directory}/{name}");
                if !paths.contains(&child.as_str()) && self.layout.logs != Some(child.as_str()) {
                    return Err(Error::Foreign(child));
                }
            }
        }
        Ok(())
    }

    fn check_dir(
        &self,
        path: &str,
        mode: u32,
        owner: (u32, u32),
        allow_private_root: bool,
    ) -> Result<()> {
        if let Some(entry) = self.host.entry(path)? {
            if entry
                != (Entry {
                    kind: Kind::Directory,
                    mode,
                    uid: owner.0,
                    gid: owner.1,
                })
                && !(allow_private_root
                    && entry
                        == (Entry {
                            kind: Kind::Directory,
                            mode: 0o700,
                            uid: 0,
                            gid: 0,
                        }))
            {
                return Err(Error::Foreign(path.into()));
            }
        }
        Ok(())
    }

    fn ensure_dir(&self, path: &str, mode: u32, owner: (u32, u32)) -> Result<()> {
        if self.host.entry(path)?.is_none() {
            self.host.create_directory(path)?;
        }
        let expected = Entry {
            kind: Kind::Directory,
            mode,
            uid: owner.0,
            gid: owner.1,
        };
        if self.host.entry(path)? != Some(expected) {
            self.host.set_directory(path, mode, owner)?;
        }
        Ok(())
    }

    fn check_file<'b>(
        &self,
        path: &str,
        mode: u32,
        digests: impl IntoIterator<Item = &'b str>,
    ) -> Result<()> {
        if let Some(entry) = self.host.entry(path)? {
            if entry
                != (Entry {
                    kind: Kind::File,
                    mode,
                    uid: 0,
                    gid: 0,
                })
            {
                return Err(Error::Foreign(path.into()));
            }
            let checksum = hash(&self.host.read(path, limit(path, self.layout))?);
            if !digests.into_iter().any(|digest| digest == checksum) {
                return Err(Error::Foreign(path.into()));
            }
        }
        Ok(())
    }

    fn put(&self, path: &str, bytes: &[u8], mode: u32) -> Result<()> {
        if self.host.entry(path)?.is_none()
            || self.host.read(path, limit(path, self.layout))? != bytes
        {
            self.host.atomic_write(path, bytes, mode)?;
        }
        Ok(())
    }
}

fn account_hash(account: &Account) -> Result<String> {
    serde_json::to_vec(account)
        .map(|bytes| hash(&bytes))
        .map_err(|_| Error::Invalid("could not encode the planned service account"))
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn limit(path: &str, layout: Layout) -> usize {
    if path == layout.binary || parent(path) == layout.assets {
        MAX_BINARY
    } else {
        DOCUMENT_LIMIT
    }
}

#[cfg(any(test, feature = "testing"))]
mod tests;

#[cfg(feature = "testing")]
pub mod testing {
    //! Fake account and service-manager operations for integration tests.
    pub use crate::tests::{Fake, FixtureDaemon};

    #[cfg(unix)]
    pub fn api_ready(address: std::net::SocketAddr, deadline: std::time::Instant) -> bool {
        assert!(address.ip().is_loopback());
        crate::host::native::probe_api(address, deadline)
    }

    #[cfg(unix)]
    pub fn state_format(program: &std::path::Path) -> Option<u32> {
        crate::host::native::probe_state_format(
            program.to_str()?,
            None,
            std::time::Duration::from_secs(8),
        )
    }

    #[cfg(unix)]
    pub fn confirm_name(input: impl std::io::BufRead, name: &str) -> crate::Result<bool> {
        crate::host::native::confirm_name(input, name)
    }
}
