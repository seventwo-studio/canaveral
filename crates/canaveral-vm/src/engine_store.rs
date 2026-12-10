//! Checksum verification for separately installed hypervisor executables.
use sha2::{Digest, Sha256};
use std::io::{self, Read};

/// Check the complete archive or installed executable against a release pin.
pub fn verify_digest(mut input: impl Read, expected: &str) -> io::Result<()> {
    let mut digest = Sha256::new();
    io::copy(&mut input, &mut digest)?;
    if format!("{:x}", digest.finalize()) == expected {
        Ok(())
    } else {
        Err(io::Error::other(
            "engine digest does not match the release pin",
        ))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{
        fs::{self, File, OpenOptions},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        path::Path,
    };

    pub(crate) fn open_host_file(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let info = file.metadata()?;
        if !info.is_file() || info.uid() != 0 || info.mode() & 0o022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }

    pub(crate) fn verify_host_directory(directory: &Path) -> io::Result<()> {
        for parent in directory.ancestors() {
            let info = fs::symlink_metadata(parent)?;
            if !info.is_dir() || info.uid() != 0 || info.mode() & 0o022 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    }

    /// The caller supplies file names from its compiled release pin.
    pub(crate) fn verify_installation(
        directory: &Path,
        binaries: &[(&str, &str)],
    ) -> io::Result<()> {
        verify_host_directory(directory)?;
        for (name, digest) in binaries {
            verify_digest(open_host_file(&directory.join(name))?, digest)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::{open_host_file, verify_host_directory, verify_installation};
