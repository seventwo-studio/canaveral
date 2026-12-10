use crate::{
    account, account_hash, hash, host::scratch_path, is_hash, limit, parent, Entry, Error, Host,
    Installer, Kind, Manifest, Operation, Platform, Release, Result, CONFIG, DOCUMENT_LIMIT,
    MAX_BINARY, ROOT, SCHEMA, STATE_BACKUP,
};

const OWNER_TAG: &str = "canaveral-core-installer-v1";

impl<H: Host> Installer<'_, H> {
    pub(super) fn save(&self, manifest: &Manifest) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|_| Error::Invalid("could not encode installer manifest"))?;
        self.host.atomic_write(self.layout.manifest, &bytes, 0o600)
    }

    pub(super) fn load(&self) -> Result<Option<Manifest>> {
        let Some(entry) = self.host.entry(self.layout.manifest)? else {
            return Ok(None);
        };
        let foreign = || Error::Foreign(self.layout.manifest.into());
        if entry
            != (Entry {
                kind: Kind::File,
                mode: 0o600,
                uid: 0,
                gid: 0,
            })
        {
            return Err(foreign());
        }
        let manifest: Manifest =
            serde_json::from_slice(&self.host.read(self.layout.manifest, DOCUMENT_LIMIT)?)
                .map_err(|_| foreign())?;
        if manifest.schema != SCHEMA
            || manifest.paths != self.layout.into()
            || manifest.config_sha256 != hash(CONFIG)
            || manifest.account_sha256 != account_hash(&manifest.account)?
            || uuid::Uuid::parse_str(&manifest.account.marker).is_err()
            || manifest.account.gid == 0
            || !match self.layout.platform {
                Platform::Linux => 600..1000,
                Platform::MacOs => 400..500,
            }
            .contains(&manifest.account.uid)
            || manifest.blobs.iter().any(|digest| !is_hash(digest))
            || (manifest.active && manifest.release.is_none())
        {
            return Err(foreign());
        }
        let pending = match &manifest.operation {
            Some(Operation::Install { target, .. }) => Some(target),
            Some(Operation::Remove {
                interrupted_target, ..
            }) => interrupted_target.as_ref(),
            None => None,
        };
        for release in manifest.release.iter().chain(pending) {
            release.version()?;
            if !is_hash(&release.binary_sha256)
                || !is_hash(&release.definition_sha256)
                || release
                    .state_format
                    .as_ref()
                    .is_some_and(|format| !format.valid())
            {
                return Err(foreign());
            }
        }
        Ok(Some(manifest))
    }

    pub(super) fn ensure_backup(&self, digest: &str, installed: &str) -> Result<()> {
        if self.host.entry(&self.asset(digest))?.is_none() {
            if self.host.entry(installed)?.is_none() {
                return Err(Error::Invalid(
                    "previous release is missing both the installed file and its rollback copy",
                ));
            }
            self.stage(
                digest,
                &self.host.read(installed, limit(installed, self.layout))?,
            )?;
        }
        Ok(())
    }

    pub(super) fn stage(&self, digest: &str, bytes: &[u8]) -> Result<()> {
        let path = self.asset(digest);
        self.check_file(&path, 0o600, [digest])?;
        if self.host.entry(&path)?.is_none() {
            self.host.atomic_write(&path, bytes, 0o600)?;
        }
        Ok(())
    }

    pub(super) fn blob(&self, digest: &str) -> Result<Vec<u8>> {
        let path = self.asset(digest);
        let bytes = self.host.read(&path, MAX_BINARY)?;
        if hash(&bytes) != digest {
            return Err(Error::Foreign(path));
        }
        Ok(bytes)
    }

    pub(super) fn asset(&self, name: &str) -> String {
        format!("{}/{name}", self.layout.assets)
    }

    pub(super) fn check_assets(&self, manifest: &Manifest) -> Result<()> {
        for name in self.host.children(self.layout.assets)? {
            let path = self.asset(&name);
            if name == STATE_BACKUP {
                // Root-only, so the copy's contents cannot change after it is saved.
                self.check_dir(&path, 0o700, ROOT, false)?;
                if self.host.entry(&path)?.map(|entry| entry.kind) != Some(Kind::Directory) {
                    return Err(Error::Foreign(path));
                }
            } else if matches!(name.as_str(), "account.import" | "group.import")
                && self.layout.platform == Platform::MacOs
            {
                let bytes = account::import_document(
                    self.layout,
                    &manifest.account,
                    name == "group.import",
                );
                self.check_file(&path, 0o600, [&hash(bytes.as_bytes())[..]])?;
            } else {
                if !manifest.blobs.contains(&name) {
                    return Err(Error::Foreign(path));
                }
                self.check_file(&path, 0o600, [&name[..]])?;
            }
        }
        Ok(())
    }

    pub(super) fn prune_assets(&self, manifest: &Manifest, keep: Option<&Release>) -> Result<()> {
        self.check_assets(manifest)?;
        for name in self.host.children(self.layout.assets)? {
            if keep.is_some_and(|release| {
                name == release.binary_sha256 || name == release.definition_sha256
            }) {
                continue;
            }
            if name == STATE_BACKUP {
                self.host.remove_directory(&self.asset(&name), true)?;
            } else {
                self.host.remove_file(&self.asset(&name))?;
            }
        }
        Ok(())
    }

    pub(super) fn finish_cleanup(&self, manifest: &mut Manifest) -> Result<()> {
        if manifest.cleanup {
            let keep = manifest.release.as_ref();
            self.prune_assets(manifest, keep)?;
            manifest.blobs.retain(|name| {
                keep.is_some_and(|release| {
                    *name == release.binary_sha256 || *name == release.definition_sha256
                })
            });
            manifest.cleanup = false;
            self.save(manifest)?;
        }
        Ok(())
    }

    pub(super) fn owner_path(&self) -> String {
        format!("{}.owner", self.layout.manifest)
    }

    pub(super) fn owns_scratch(&self) -> Result<bool> {
        let path = self.owner_path();
        match self.host.entry(&path)? {
            None => Ok(false),
            Some(entry)
                if entry.kind == Kind::Symlink
                    && entry.uid == 0
                    && self.host.link_target(&path)? == std::path::Path::new(OWNER_TAG) =>
            {
                Ok(true)
            }
            Some(_) => Err(Error::Foreign(path)),
        }
    }

    pub(super) fn claim_scratch(&self) -> Result<()> {
        if !self.owns_scratch()? {
            self.host.create_link(&self.owner_path(), OWNER_TAG)?;
        }
        Ok(())
    }

    pub(super) fn recover_scratch(&self) -> Result<()> {
        let owned = self.owns_scratch()?;
        if !owned && self.host.entry(self.layout.manifest)?.is_some() {
            return Err(Error::Foreign(self.layout.manifest.into()));
        }
        for directory in [
            parent(self.layout.manifest),
            parent(self.layout.binary),
            parent(self.layout.definition),
            parent(self.layout.config),
            self.layout.assets,
        ] {
            let scratch = scratch_path(directory);
            if let Some(entry) = self.host.entry(&scratch)? {
                if !owned
                    || entry.kind != Kind::File
                    || entry.uid != 0
                    || !matches!(entry.mode, 0o600 | 0o644 | 0o755)
                {
                    return Err(Error::Foreign(scratch));
                }
                self.host.remove_file(&scratch)?;
            }
        }
        Ok(())
    }

    pub(super) fn release_scratch(&self) -> Result<()> {
        if self.owns_scratch()? {
            self.host.remove_file(&self.owner_path())?;
        }
        Ok(())
    }
}
