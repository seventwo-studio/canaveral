use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(path)
}

pub fn open_private(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a regular user-only file",
        ));
    }
    Ok(file)
}

pub fn read(path: &Path) -> io::Result<String> {
    read_small(open_private(path, false)?)
}

pub fn read_owned_credential(path: &Path) -> io::Result<String> {
    let bad_owner = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "credential file must belong to the current user and have mode 0600",
        )
    };
    let file = open_private(path, false)?;
    let owner = std::process::Command::new("/usr/bin/id")
        .arg("-u")
        .output()?;
    let uid: u32 = std::str::from_utf8(&owner.stdout)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|_| owner.status.success())
        .ok_or_else(bad_owner)?;
    let metadata = file.metadata()?;
    if metadata.uid() != uid || metadata.mode() & 0o7777 != 0o600 {
        return Err(bad_owner());
    }
    read_small(file)
}

fn read_small(file: File) -> io::Result<String> {
    let mut result = String::new();
    file.take(8193).read_to_string(&mut result)?;
    if result.len() > 8192 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "credential file is too large",
        ));
    }
    Ok(result)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn write_durable(path: &Path, contents: &[u8], replace: bool) -> io::Result<()> {
    write(path, contents, replace)?;
    File::open(parent(path))?.sync_all()
}

pub fn write(path: &Path, contents: &[u8], replace: bool) -> io::Result<()> {
    let parent = parent(path);
    private_dir(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(contents)?;
    file.as_file().sync_all()?;
    if replace {
        file.persist(path)?;
    } else {
        file.persist_noclobber(path)?;
    }
    Ok(())
}

pub fn remove_durable(path: &Path) -> io::Result<()> {
    remove(path)?;
    File::open(parent(path))?.sync_all()
}

pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
