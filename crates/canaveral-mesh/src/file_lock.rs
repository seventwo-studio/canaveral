//! An exclusive file lock that is released before its descriptor closes.
use std::fs::File;
use std::io;

/// A held lock. A concurrent spawn holds a copy of the open file description
/// between fork and exec, so closing only this descriptor would leave the lock
/// held. Dropping this unlocks first.
pub(crate) struct FileLock(File);

impl FileLock {
    /// Takes the lock without waiting.
    pub(crate) fn try_lock(file: File) -> io::Result<Self> {
        file.try_lock().map_err(io::Error::from)?;
        Ok(Self(file))
    }

    /// Guards a file this process has already locked.
    #[cfg_attr(
        not(all(target_os = "macos", target_arch = "aarch64")),
        allow(dead_code)
    )]
    pub(crate) fn held(file: File) -> Self {
        Self(file)
    }

    /// A duplicate of the locked description, as a child holds before exec.
    #[cfg(test)]
    pub(crate) fn inherited(&self) -> File {
        self.0.try_clone().unwrap()
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_lock_releases_an_inherited_description() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        let open = || File::create(&path).unwrap();
        let held = FileLock::try_lock(open()).unwrap();
        assert!(FileLock::try_lock(open()).is_err());
        let inherited = held.inherited();
        drop(held);
        FileLock::try_lock(open()).unwrap();
        drop(inherited);
    }
}
