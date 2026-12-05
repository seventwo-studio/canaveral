use crate::{records::Rows, Identity, OpenError, OpenOptions, StoreHealth};
use canaveral_domain::{StorageResult, StoreError};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, TryLockError},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const APPLICATION_ID: u32 = 0x434e5653; // CNVS
pub(crate) const SCHEMA_VERSION: u32 = 1;

#[derive(Clone)]
pub(crate) struct Database {
    identity: Identity,
    handle: Arc<Mutex<Option<Handle>>>,
}

pub(crate) struct Handle {
    pub(crate) connection: Connection,
    // Struct field drop order closes SQLite before releasing the file lock.
    _lock: File,
    path: PathBuf,
    journal: PathBuf,
    #[cfg(test)]
    pub(crate) fault: Option<crate::tests::Fault>,
}

pub(crate) fn sql_error(error: rusqlite::Error) -> StoreError {
    use rusqlite::{Error, ErrorCode};
    match error {
        Error::SqliteFailure(code, _) => match code.code {
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => StoreError::Corrupt,
            _ => StoreError::Unavailable,
        },
        _ => StoreError::Corrupt,
    }
}

pub(crate) fn encode<T: Serialize>(value: &T) -> StorageResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| StoreError::Corrupt)
}

pub(crate) fn decode<T: DeserializeOwned>(data: &[u8]) -> StorageResult<T> {
    serde_json::from_slice(data).map_err(|_| StoreError::Corrupt)
}

impl Database {
    pub(crate) fn open(path: PathBuf, options: OpenOptions) -> Result<Self, OpenError> {
        let path = match fs::canonicalize(&path) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = path.file_name().ok_or_else(unavailable)?;
                let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
                fs::canonicalize(parent.unwrap_or_else(|| Path::new(".")))
                    .map_err(|_| unavailable())?
                    .join(name)
            }
            Err(_) => return Err(unavailable()),
        };
        let mut file_options = fs::OpenOptions::new();
        file_options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file_options.mode(0o600);
        }
        // SQLite can use flock internally on macOS, so lock a separate file.
        let lock = file_options
            .open(sidecar(&path, "-lock"))
            .map_err(|_| unavailable())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(OpenError::InUse),
            Err(TryLockError::Error(_)) => return Err(unavailable()),
        }

        file_options.open(&path).map_err(|_| unavailable())?;
        let mut connection =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(open_sql)?;
        connection
            .execute_batch(
                "PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON; PRAGMA temp_store=MEMORY;",
            )
            .map_err(open_sql)?;
        let version: u32 = pragma(&connection, "user_version")?;
        if version > SCHEMA_VERSION {
            return Err(OpenError::NewerSchema {
                found: version,
                supported: SCHEMA_VERSION,
            });
        }
        let app_id: u32 = pragma(&connection, "application_id")?;
        let initial_identity = if app_id == APPLICATION_ID && version != 0 {
            let identity = read_identity(&connection)?;
            check_identity(identity, options)?;
            Some(identity)
        } else if app_id == 0 && version == 0 {
            let objects: i64 = connection
                .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
                .map_err(open_sql)?;
            if objects != 0 {
                return Err(OpenError::ForeignDatabase);
            }
            None
        } else {
            return Err(OpenError::ForeignDatabase);
        };

        let mode: String = connection
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .map_err(open_sql)?;
        if mode != "delete" {
            return Err(OpenError::InvalidSchema);
        }
        let identity = migrate(&mut connection, version, initial_identity, options)?;
        let handle = Handle {
            connection,
            _lock: lock,
            journal: sidecar(&path, "-journal"),
            path,
            #[cfg(test)]
            fault: None,
        };
        Ok(Self {
            identity,
            handle: Arc::new(Mutex::new(Some(handle))),
        })
    }

    pub(crate) fn identity(&self) -> Identity {
        self.identity
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Handle) -> StorageResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        let handle = self.handle.clone();
        tokio::task::spawn_blocking(move || {
            work(
                handle
                    .lock()
                    .map_err(|_| StoreError::Unavailable)?
                    .as_mut()
                    .ok_or(StoreError::Unavailable)?,
            )
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }

    pub(crate) async fn close(self) -> StorageResult<()> {
        tokio::task::spawn_blocking(move || {
            let handle = self
                .handle
                .lock()
                .map_err(|_| StoreError::Unavailable)?
                .take();
            if let Some(handle) = handle {
                // Keep the OS lock while SQLite finishes closing.
                handle
                    .connection
                    .close()
                    .map_err(|(_, error)| sql_error(error))?;
            }
            Ok(())
        })
        .await
        .map_err(|_| StoreError::Unavailable)?
    }

    pub(crate) async fn snapshot<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Rows<'_>) -> StorageResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        self.run(move |handle| {
            let tx = handle.connection.transaction().map_err(sql_error)?;
            read(&Rows::new(
                &tx,
                #[cfg(test)]
                None,
            ))
        })
        .await
    }

    pub(crate) async fn health(&self) -> StorageResult<StoreHealth> {
        self.run(|handle| {
            let connection = &handle.connection;
            let position = crate::raft::last_applied(connection)?;
            let schema_version = connection
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .map_err(sql_error)?;
            let main = fs::metadata(&handle.path)
                .map_err(|_| StoreError::Unavailable)?
                .len();
            let journal = match fs::metadata(&handle.journal) {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
                Err(_) => return Err(StoreError::Unavailable),
            };
            Ok(StoreHealth {
                last_applied: position.map(|pos| pos.index),
                schema_version,
                size_bytes: main + journal,
            })
        })
        .await
    }
}

pub(crate) fn raft_state<T: DeserializeOwned>(
    db: &Connection,
    key: &str,
) -> StorageResult<Option<T>> {
    db.query_row("SELECT data FROM raft_state WHERE key = ?1", [key], |row| {
        row.get::<_, Vec<u8>>(0)
    })
    .optional()
    .map_err(sql_error)?
    .map(|value| decode(&value))
    .transpose()
}

pub(crate) fn save_raft_state<T: Serialize>(
    db: &Connection,
    key: &str,
    value: &T,
) -> StorageResult<()> {
    db.execute(
        "INSERT INTO raft_state(key, data) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET data = excluded.data",
        params![key, encode(value)?],
    ).map_err(sql_error)?;
    Ok(())
}

fn unavailable() -> OpenError {
    OpenError::Storage(StoreError::Unavailable)
}

fn open_sql(error: rusqlite::Error) -> OpenError {
    OpenError::Storage(sql_error(error))
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    name.into()
}

fn pragma(db: &Connection, name: &str) -> Result<u32, OpenError> {
    db.pragma_query_value(None, name, |row| row.get(0))
        .map_err(open_sql)
}

fn read_identity(db: &Connection) -> Result<Identity, OpenError> {
    let (installation_id, node_id): (Vec<u8>, Vec<u8>) = db
        .query_row(
            "SELECT installation_id, node_id FROM identity WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| OpenError::InvalidSchema)?;
    Ok(Identity {
        installation_id: Uuid::from_slice(&installation_id)
            .map_err(|_| OpenError::InvalidSchema)?,
        node_id: Uuid::from_slice(&node_id).map_err(|_| OpenError::InvalidSchema)?,
    })
}

fn check_identity(identity: Identity, options: OpenOptions) -> Result<(), OpenError> {
    if let Some(expected) = options.node_id.filter(|id| *id != identity.node_id) {
        return Err(OpenError::ForeignNode {
            expected,
            found: identity.node_id,
        });
    }
    if let Some(expected) = options
        .installation_id
        .filter(|id| *id != identity.installation_id)
    {
        return Err(OpenError::ForeignInstallation {
            expected,
            found: identity.installation_id,
        });
    }
    Ok(())
}

fn migrate(
    db: &mut Connection,
    version: u32,
    existing: Option<Identity>,
    options: OpenOptions,
) -> Result<Identity, OpenError> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .map_err(open_sql)?;
    let identity = existing.unwrap_or_else(|| Identity {
        installation_id: options.installation_id.unwrap_or_else(Uuid::new_v4),
        node_id: options.node_id.unwrap_or_else(Uuid::new_v4),
    });

    for next in version + 1..=SCHEMA_VERSION {
        match next {
            1 => {
                tx.execute_batch(include_str!("schema_v1.sql"))
                    .map_err(open_sql)?;
                tx.execute(
                    "INSERT INTO identity VALUES (1, ?1, ?2)",
                    params![
                        identity.installation_id.as_bytes().as_slice(),
                        identity.node_id.as_bytes().as_slice()
                    ],
                )
                .map_err(open_sql)?;
                tx.pragma_update(None, "application_id", APPLICATION_ID)
                    .map_err(open_sql)?;
            }
            _ => return Err(OpenError::InvalidSchema),
        }
        tx.pragma_update(None, "user_version", next)
            .map_err(open_sql)?;
    }
    tx.commit().map_err(open_sql)?;
    Ok(identity)
}

pub(crate) fn sql_index(value: u64) -> StorageResult<i64> {
    i64::try_from(value).map_err(|_| StoreError::Corrupt)
}
