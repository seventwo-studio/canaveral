use crate::{Error, State};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::path::Path;

const WATERMARK: &str = ".network-watermark.sqlite";
pub(crate) const CHECKPOINT: &str = ".network.sqlite";
const FORMAT: &[u8] = b"CNVNET04";
const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Boundary {
    StageCommitted,
    WatermarkCommitted,
    CheckpointCommitted,
    Dispatch,
}

pub(crate) struct Journal {
    _lock: File,
    checkpoint: Connection,
    watermark: Connection,
    healthy: bool,
    #[cfg(test)]
    pub(crate) trace: Vec<Boundary>,
    #[cfg(test)]
    pub(crate) cut: Option<usize>,
}

fn present(path: &Path) -> Result<bool, Error> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(Error::PrivateRoot),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn database(path: &Path, create: bool) -> Result<Connection, Error> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let connection = Connection::open_with_flags(path, flags)?;
    connection.execute_batch(
        "PRAGMA journal_mode=DELETE;
        PRAGMA synchronous=EXTRA;
        PRAGMA fullfsync=ON;
        PRAGMA trusted_schema=OFF;",
    )?;
    Ok(connection)
}

fn digest(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

impl Journal {
    pub(crate) fn open(root: &Path, initial: State) -> Result<(Self, State), Error> {
        if !root.is_absolute() || root.canonicalize()? != root || !root.symlink_metadata()?.is_dir()
        {
            return Err(Error::PrivateRoot);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if root.metadata()?.permissions().mode() & 0o077 != 0 {
                return Err(Error::PrivateRoot);
            }
        }
        let lock_path = root.join(".network.lock");
        present(&lock_path)?;
        let (lock, first_open) = match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(lock) => (lock, true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (
                OpenOptions::new().read(true).write(true).open(lock_path)?,
                false,
            ),
            Err(error) => return Err(error.into()),
        };
        lock.try_lock().map_err(|_| Error::PrivateRoot)?;
        let marker_path = root.join(WATERMARK);
        let journal_path = root.join(CHECKPOINT);
        let marker_exists = present(&marker_path)?;
        let journal_exists = present(&journal_path)?;
        if !first_open && !marker_exists && !journal_exists {
            return Err(Error::Journal);
        }
        if !marker_exists && journal_exists {
            return Err(Error::Journal);
        }
        let watermark = database(&marker_path, !marker_exists)?;
        watermark.execute_batch("CREATE TABLE IF NOT EXISTS watermark (id INTEGER PRIMARY KEY CHECK(id=1), digest BLOB NOT NULL);")?;
        let pin: Option<Vec<u8>> = watermark
            .query_row("SELECT digest FROM watermark WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()?;
        if pin.is_some() && !journal_exists {
            return Err(Error::Journal);
        }
        let checkpoint = database(&journal_path, !journal_exists)?;
        checkpoint.execute_batch("CREATE TABLE IF NOT EXISTS checkpoint (slot INTEGER PRIMARY KEY CHECK(slot IN (0,1)), bytes BLOB NOT NULL);")?;
        let mut journal = Self {
            _lock: lock,
            checkpoint,
            watermark,
            healthy: true,
            #[cfg(test)]
            trace: Vec::new(),
            #[cfg(test)]
            cut: None,
        };
        let Some(pin) = pin else {
            if journal.read(0)?.is_some() {
                return Err(Error::Journal);
            }
            journal.save(&initial)?;
            return Ok((journal, initial));
        };
        let bytes = match journal.read(0)? {
            Some(bytes) if digest(&bytes) == pin => bytes,
            _ => {
                let staged = journal.read(1)?.ok_or(Error::Journal)?;
                if digest(&staged) != pin {
                    return Err(Error::Journal);
                }
                journal.promote()?;
                staged
            }
        };
        let payload = bytes.strip_prefix(FORMAT).ok_or(Error::Journal)?;
        let state = serde_json::from_slice(payload).map_err(|_| Error::Journal)?;
        Ok((journal, state))
    }

    fn read(&self, slot: u8) -> Result<Option<Vec<u8>>, Error> {
        let length: Option<i64> = self
            .checkpoint
            .query_row(
                "SELECT length(bytes) FROM checkpoint WHERE slot=?1",
                [slot],
                |row| row.get(0),
            )
            .optional()?;
        if length.is_some_and(|length| length > MAX_BYTES as i64) {
            return Err(Error::Journal);
        }
        Ok(self
            .checkpoint
            .query_row(
                "SELECT bytes FROM checkpoint WHERE slot=?1",
                [slot],
                |row| row.get(0),
            )
            .optional()?)
    }

    #[cfg(test)]
    pub(crate) fn set_healthy(&mut self, healthy: bool) {
        self.healthy = healthy;
    }

    pub(crate) fn healthy(&self) -> Result<(), Error> {
        if self.healthy {
            Ok(())
        } else {
            Err(Error::Journal)
        }
    }

    pub(crate) fn save(&mut self, state: &State) -> Result<(), Error> {
        self.healthy()?;
        let result = self.publish(state);
        self.healthy = result.is_ok();
        result
    }

    fn publish(&mut self, state: &State) -> Result<(), Error> {
        let mut bytes = FORMAT.to_vec();
        serde_json::to_writer(&mut bytes, state).map_err(|_| Error::Journal)?;
        if bytes.len() > MAX_BYTES {
            return Err(Error::Journal);
        }
        self.stage(&bytes)?;
        self.pin(&digest(&bytes))?;
        self.promote()
    }

    fn stage(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let transaction = self.checkpoint.transaction()?;
        transaction.execute("INSERT OR REPLACE INTO checkpoint VALUES (1,?1)", [bytes])?;
        transaction.commit()?;
        self.boundary(Boundary::StageCommitted)
    }

    fn pin(&mut self, hash: &[u8]) -> Result<(), Error> {
        let transaction = self.watermark.transaction()?;
        transaction.execute("INSERT OR REPLACE INTO watermark VALUES (1,?1)", [hash])?;
        transaction.commit()?;
        self.boundary(Boundary::WatermarkCommitted)
    }

    fn promote(&mut self) -> Result<(), Error> {
        let transaction = self.checkpoint.transaction()?;
        let written = transaction.execute(
            "INSERT OR REPLACE INTO checkpoint SELECT 0, bytes FROM checkpoint WHERE slot=1",
            params![],
        )?;
        if written != 1 {
            return Err(Error::Journal);
        }
        transaction.execute("DELETE FROM checkpoint WHERE slot=1", [])?;
        transaction.commit()?;
        self.boundary(Boundary::CheckpointCommitted)
    }

    pub(crate) fn dispatch(&mut self) -> Result<(), Error> {
        self.boundary(Boundary::Dispatch)
    }

    fn boundary(&mut self, boundary: Boundary) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.trace.push(boundary);
            if let Some(remaining) = self.cut.as_mut() {
                if *remaining == 0 {
                    self.healthy = false;
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                *remaining -= 1;
            }
        }
        let _ = boundary;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn sqlite_connections_require_durable_commits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    for path in [CHECKPOINT, WATERMARK] {
        let connection = database(&root.join(path), true).unwrap();
        let synchronous: i32 = connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        let fullfsync: i32 = connection
            .pragma_query_value(None, "fullfsync", |row| row.get(0))
            .unwrap();
        let rollback: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(
            (synchronous, fullfsync, rollback.as_str()),
            (3, 1, "delete")
        );
    }
}

#[cfg(test)]
#[test]
fn rejects_previous_checkpoint_format() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let initial = State {
        root: uuid::Uuid::new_v4(),
        range: crate::Range {
            base: "10.0.0.0".parse().unwrap(),
            prefix: 24,
            project_prefix: 27,
        },
        boot: uuid::Uuid::new_v4(),
        fenced: Default::default(),
        retired: Default::default(),
        projects: Default::default(),
        receipts: Default::default(),
        floor: None,
        pending: Default::default(),
        fences: Default::default(),
    };
    for predecessor in [b"CNVNET02", b"CNVNET03"] {
        let root = root.join(std::str::from_utf8(predecessor).unwrap());
        std::fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let (mut journal, _) = Journal::open(&root, initial.clone()).unwrap();
        let mut bytes = journal.read(0).unwrap().unwrap();
        assert_eq!(&bytes[..FORMAT.len()], b"CNVNET04");
        bytes[..FORMAT.len()].copy_from_slice(predecessor);
        journal.stage(&bytes).unwrap();
        journal.pin(&digest(&bytes)).unwrap();
        journal.promote().unwrap();
        drop(journal);
        assert!(matches!(
            Journal::open(&root, initial.clone()),
            Err(Error::Journal)
        ));
    }
}
