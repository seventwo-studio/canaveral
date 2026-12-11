use crate::Error;
use rustix::fs::{self, Mode, OFlags};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const MIB: u64 = 1024 * 1024;
const JOURNAL_HEADROOM: u64 = 160 * MIB;

/// Installed containerd must put its entire root on this dedicated bounded
/// local filesystem. Journal storage must use another filesystem.
pub struct ImageDiskBudget {
    pub root: PathBuf,
    pub max_cache_bytes: u64,
    pub max_image_bytes: u64,
}

pub(super) struct Disk {
    cache: File,
    journal: File,
    pub max_image_bytes: u64,
}

impl Disk {
    pub(super) fn open(config: &ImageDiskBudget, journal: &Path) -> Result<Self, Error> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        if config.root.canonicalize()? != config.root
            || !(16 * MIB..=config.max_cache_bytes).contains(&config.max_image_bytes)
        {
            return Err(Error::PrivateDirectory);
        }
        let cache = File::from(fs::open(&config.root, flags, Mode::empty())?);
        let journal = File::from(fs::open(journal, flags, Mode::empty())?);
        if cache.metadata()?.dev() == journal.metadata()?.dev()
            || cache.metadata()?.uid() != 0
            || cache.metadata()?.mode() & 0o022 != 0
            || !matches!(
                fs::fstatfs(&cache)?.f_type as u32,
                0x0000_ef53 | 0x5846_5342 | 0x9123_683e
            )
        {
            return Err(Error::PrivateDirectory);
        }
        let mount = fs::fstatvfs(&cache)?;
        if mount.f_blocks.saturating_mul(mount.f_frsize) > config.max_cache_bytes {
            return Err(Error::PrivateDirectory);
        }
        let disk = Self {
            cache,
            journal,
            max_image_bytes: config.max_image_bytes,
        };
        disk.check_journal()?;
        Ok(disk)
    }

    pub(super) fn check_journal(&self) -> Result<(), Error> {
        require_space(&self.journal, JOURNAL_HEADROOM)
    }

    pub(super) fn check_cache(&self, minimum: u64) -> Result<(), Error> {
        require_space(&self.cache, minimum)
    }

    pub(super) fn cache_block_size(&self) -> Result<u64, Error> {
        Ok(fs::fstatvfs(&self.cache)?.f_frsize)
    }
}

fn require_space(file: &File, minimum: u64) -> Result<(), Error> {
    let mount = fs::fstatvfs(file)?;
    if mount.f_bavail.saturating_mul(mount.f_frsize) < minimum || mount.f_favail == 0 {
        return Err(Error::EngineUnavailable);
    }
    Ok(())
}
