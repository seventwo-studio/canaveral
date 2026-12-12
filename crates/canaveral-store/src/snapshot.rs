use crate::{
    database::{encode, raft_state, save_raft_state, sql_error, sql_index, Database},
    raft::{io_error, last_applied, Types, APPLIED, MEMBERSHIP},
    records::Rows,
    StoreMarker,
};
use canaveral_domain::{
    ChangeRecord, Record, RecordKey, Resource, Subject, Transaction, MAX_NODE_RESERVATIONS,
    PHASE_ZERO_CHANGE_RETENTION,
};
use openraft::type_config::alias::{SnapshotMetaOf, SnapshotOf};
use rusqlite::{params, Connection};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex, OnceLock, PoisonError,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Format 3 stores failover provenance on each reservation and validates the
/// node reservation limit by it. Format 2 images, written before that rule,
/// are refused rather than installed under it. Format 27 added permanent
/// resource records, report permits and quota totals. Format 28 added
/// lease-key records, and format 29 added permanent reconcile records.
/// Format 30 carries that state for control replication. Format 31 adds
/// durable volume records. Format 32 adds control membership intents,
/// effects, receipts and trust evidence. Format 33 adds service replica
/// health, retiring spans and restart streaks. Format 34 adds leaf pins,
/// endpoint updates, departing-voter dispositions and trust checkpoint
/// archives to the control state. Format 35 adds leader-command intents, renewal
/// confirmations and the snapshot boundary entry identity. Install requires
/// the exact marker. Format 36 adds protected execution admission and renewal
/// ledgers to the record stream. Format 37 adds remote placement progress.
/// Format 38 also retains authenticated host contact.
pub(crate) const FORMAT: &str = crate::format::SNAPSHOT_FORMAT;
const MAGIC: &[u8; 8] = match FORMAT.as_bytes().first_chunk() {
    Some(magic) if FORMAT.len() == 8 => magic,
    _ => panic!("snapshot format is eight bytes"),
};
const FOOTER: u64 = 16;
const CHUNK: usize = 64 * 1024;
pub(crate) const MAX_FRAME: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const SNAPSHOT_META: &str = "snapshot_meta";
pub(crate) const SNAPSHOT_BOUNDARY: &str = "snapshot_boundary";
pub(crate) const SNAPSHOT_SIZE: &str = "snapshot_size";
pub(crate) type Meta = SnapshotMetaOf<Types>;
pub(crate) type Snapshot = SnapshotOf<Types, SnapshotFile>;

pub(crate) struct SnapshotFile {
    file: File,
    verified: Option<Box<VerifiedSnapshot>>,
}

struct VerifiedSnapshot {
    header: Header,
    body: u64,
    limits: crate::SnapshotLimits,
}

impl From<File> for SnapshotFile {
    fn from(file: File) -> Self {
        Self {
            file,
            verified: None,
        }
    }
}

impl SnapshotFile {
    pub(crate) fn verified(
        file: File,
        header: Header,
        body: u64,
        limits: crate::SnapshotLimits,
    ) -> Self {
        Self {
            file,
            verified: Some(Box::new(VerifiedSnapshot {
                header,
                body,
                limits,
            })),
        }
    }

    pub(crate) fn into_file(self) -> File {
        self.file
    }
}

impl std::ops::Deref for SnapshotFile {
    type Target = File;
    fn deref(&self) -> &File {
        &self.file
    }
}

impl std::ops::DerefMut for SnapshotFile {
    fn deref_mut(&mut self) -> &mut File {
        self.verified = None;
        &mut self.file
    }
}

/// Openraft 0.10.2 treats a builder error as fatal. Prepare optional builds
/// outside its worker, then hand it only a completed or required snapshot.
#[derive(Default)]
pub(crate) struct BuildQueue {
    pending: Mutex<Pending>,
    last_loss_hold_warning: Mutex<Option<Instant>>,
    consecutive_failures: AtomicU32,
    cancelled: AtomicBool,
    clock: OnceLock<Arc<dyn crate::replication::Clock>>,
}

#[derive(Default)]
enum Pending {
    #[default]
    Idle,
    Building(tokio::task::JoinHandle<io::Result<Snapshot>>),
    Retry(Instant),
    Stopped,
}

impl BuildQueue {
    #[cfg(test)]
    pub(crate) fn in_backoff(&self) -> bool {
        matches!(*self.pending.lock().unwrap(), Pending::Retry(_))
    }

    pub(crate) fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures.load(Ordering::Acquire)
    }

    pub(crate) fn set_clock(&self, clock: Arc<dyn crate::replication::Clock>) {
        let _ = self.clock.set(clock);
    }

    fn now(&self) -> Instant {
        self.clock.get().map_or_else(
            || tokio::time::Instant::now().into_std(),
            |clock| clock.now(),
        )
    }

    fn note_loss_hold(&self) {
        let now = self.now();
        let mut last = self
            .last_loss_hold_warning
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if last.is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(60)) {
            eprintln!("Raft snapshot deferred by loss prefix retention");
            *last = Some(now);
        }
    }

    fn check_cancelled(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(())
    }

    pub(crate) async fn take_or_start(&self, db: &Database) -> Option<Snapshot> {
        let finished = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            match &*pending {
                Pending::Stopped => return None,
                Pending::Building(task) if !task.is_finished() => return None,
                Pending::Retry(at) if *at > self.now() => return None,
                Pending::Building(_) => {
                    let Pending::Building(task) = std::mem::take(&mut *pending) else {
                        unreachable!()
                    };
                    task
                }
                _ => {
                    let db = db.clone();
                    *pending = Pending::Building(tokio::spawn(async move { build(&db).await }));
                    return None;
                }
            }
        };
        match finished.await {
            Ok(Ok(snapshot)) => {
                self.consecutive_failures.store(0, Ordering::Release);
                Some(snapshot)
            }
            Ok(Err(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                if matches!(*pending, Pending::Idle) {
                    *pending = Pending::Retry(self.now() + Duration::from_secs(2));
                }
                None
            }
            error => {
                let kind = error.ok().and_then(Result::err).map(|error| error.kind());
                eprintln!("optional Raft snapshot build failed ({kind:?}); retrying after backoff");
                let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                if matches!(*pending, Pending::Idle) {
                    let failures = self.consecutive_failures().saturating_add(1);
                    self.consecutive_failures.store(failures, Ordering::Release);
                    *pending = Pending::Retry(self.now() + retry_delay(failures));
                }
                None
            }
        }
    }

    pub(crate) fn ready_for_trigger(&self) -> bool {
        match &*self.pending.lock().unwrap_or_else(PoisonError::into_inner) {
            Pending::Building(task) => task.is_finished(),
            Pending::Retry(at) => self.now() >= *at,
            _ => false,
        }
    }

    pub(crate) fn stop(&self) {
        self.cancelled.store(true, Ordering::Release);
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Pending::Building(task) = std::mem::replace(&mut *pending, Pending::Stopped) {
            task.abort();
        }
    }
}

fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs((5 << failures.saturating_sub(1).min(6)).min(120))
}

pub(crate) enum Builder {
    Ready(Option<Snapshot>),
    Required(Database),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Header {
    raft_format: u32,
    installation: Uuid,
    epoch: u64,
    pub(crate) meta: Meta,
    boundary: crate::replication::EntryIdentity,
    floor: u64,
    latest: u64,
    records: u64,
    control: crate::replication::ControlState,
    leader_command: Option<crate::replication::PendingLeaderCommand>,
    renewals: crate::replication::renewal::History,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Row {
    Record { key: RecordKey, value: Record },
    Change { value: ChangeRecord },
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn sql(error: rusqlite::Error) -> io::Error {
    io_error(sql_error(error))
}

fn write_frame(out: &mut impl Write, parts: &[&[u8]]) -> io::Result<()> {
    let size = parts
        .iter()
        .try_fold(0_u64, |size, part| size.checked_add(part.len() as u64))
        .ok_or_else(|| invalid("snapshot frame length overflow"))?;
    out.write_all(&size.to_be_bytes())?;
    for part in parts {
        for chunk in part.chunks(CHUNK) {
            out.write_all(chunk)?;
        }
    }
    Ok(())
}

fn read_frame<T: DeserializeOwned>(
    input: &mut io::Take<BufReader<&mut File>>,
    limit: u64,
) -> io::Result<T> {
    let mut size = [0; 8];
    input.read_exact(&mut size)?;
    let size = u64::from_be_bytes(size);
    if size == 0 || size > limit || size > input.limit() {
        return Err(invalid("invalid snapshot frame length"));
    }
    let mut frame = input.take(size);
    let decoder = &mut serde_json::Deserializer::from_reader(&mut frame);
    let value =
        T::deserialize(&mut *decoder).map_err(|_| invalid("invalid snapshot frame data"))?;
    decoder
        .end()
        .map_err(|_| invalid("invalid snapshot frame data"))?;
    if frame.limit() != 0 {
        return Err(invalid("truncated snapshot frame"));
    }
    Ok(value)
}

// CRC-64/ECMA-182 detects accidental corruption. Peer authentication and
// authorization belong to the transport. The CRC is not used as authentication.
const CRC_TABLE: [u64; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = (index as u64) << 56;
        let mut bit = 0;
        while bit < 8 {
            let polynomial = if value >> 63 != 0 {
                0x42F0_E1EB_A9EA_3693
            } else {
                0
            };
            value = (value << 1) ^ polynomial;
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
};

fn checksum(file: &mut File, size: u64, check: impl Fn() -> io::Result<()>) -> io::Result<u64> {
    file.rewind()?;
    let mut crc = 0;
    let mut remaining = size;
    let mut chunk = [0; CHUNK];
    while remaining > 0 {
        check()?;
        let count = remaining.min(CHUNK as u64) as usize;
        file.read_exact(&mut chunk[..count])?;
        for byte in &chunk[..count] {
            crc = (crc << 8) ^ CRC_TABLE[((crc >> 56) as u8 ^ byte) as usize];
        }
        remaining -= count as u64;
    }
    Ok(crc)
}

fn scan_header(input: &mut io::Take<BufReader<&mut File>>, limit: u64) -> io::Result<Header> {
    let mut magic = [0; MAGIC.len()];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("unsupported snapshot format"));
    }
    read_frame(input, limit)
}

pub(crate) fn validate(
    file: &mut File,
    identity: StoreMarker,
    limits: crate::SnapshotLimits,
) -> io::Result<(Header, u64)> {
    let (header, body) = envelope(file, identity, limits)?;
    visit(&header, file, body, limits.frame_bytes, |_| Ok(()))?;
    Ok((header, body))
}

fn envelope(
    file: &mut File,
    identity: StoreMarker,
    limits: crate::SnapshotLimits,
) -> io::Result<(Header, u64)> {
    let size = file.metadata()?.len();
    if !(MAGIC.len() as u64 + FOOTER..=limits.total_bytes).contains(&size) {
        return Err(invalid("invalid snapshot size"));
    }
    let body = size - FOOTER;
    let mut footer = [0; FOOTER as usize];
    file.seek(SeekFrom::Start(body))?;
    file.read_exact(&mut footer)?;
    if footer[..8] != size.to_be_bytes()
        || footer[8..] != checksum(file, body, || Ok(()))?.to_be_bytes()
    {
        return Err(invalid("snapshot length or checksum mismatch"));
    }
    file.rewind()?;
    let header = scan_header(&mut BufReader::new(file).take(body), limits.frame_bytes)?;
    if header.raft_format != crate::database::RAFT_FORMAT {
        return Err(invalid("incompatible snapshot store format"));
    }
    if header.installation != identity.installation_id || header.epoch != identity.epoch {
        return Err(invalid("snapshot belongs to another installation or epoch"));
    }
    let id = header
        .meta
        .last_log_id
        .ok_or_else(|| invalid("missing snapshot position"))?;
    let member = header
        .meta
        .last_membership
        .log_id()
        .as_ref()
        .ok_or_else(|| invalid("missing snapshot membership position"))?;
    if id.index > i64::MAX as u64
        || member.index > id.index
        || member > &id
        || header.latest < header.floor
        || header.latest > i64::MAX as u64
        || header.latest - header.floor > PHASE_ZERO_CHANGE_RETENTION as u64
    {
        return Err(invalid(
            "invalid snapshot position, membership or change bounds",
        ));
    }
    let membership = &header.meta.last_membership;
    if membership.voter_ids().next().is_none()
        || membership
            .voter_ids()
            .any(|id| membership.get_node(&id).is_none())
        || membership.nodes().any(|(id, member)| *id != member.node_id)
    {
        return Err(invalid("invalid snapshot members"));
    }
    if header
        .leader_command
        .as_ref()
        .is_some_and(|pending| !pending.valid(identity, id, membership))
    {
        return Err(invalid("invalid snapshot leader command"));
    }
    if header.boundary.position != crate::replication::LogPosition::from_log_id(&id) {
        return Err(invalid("invalid snapshot boundary identity"));
    }
    if !header.renewals.valid(identity, id) {
        return Err(invalid("invalid snapshot renewal history"));
    }
    if !header.control.valid_snapshot(identity, id, membership) {
        return Err(invalid("invalid snapshot control state"));
    }
    Ok((header, body))
}

pub(crate) async fn build(db: &Database) -> io::Result<Snapshot> {
    let identity = db.marker();
    let build_db = db.clone();
    #[cfg(test)]
    let fault = db
        .run(|handle| Ok(handle.fault.clone()))
        .await
        .map_err(io_error)?;
    let (mut snapshot, boundary) = db
        .snapshot_io(move |reader, directory| {
            let queue = build_db.snapshot_build();
            queue.check_cancelled()?;
            let tx = reader.transaction().map_err(sql)?;
            let last = last_applied(&tx)
                .map_err(io_error)?
                .ok_or_else(|| invalid("snapshot requires an applied entry"))?;
            if crate::replication::loss_retention::blocks_compaction(&tx, last.index)
                .map_err(io_error)?
            {
                queue.note_loss_hold();
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "loss prefix retained",
                ));
            }
            let boundary = crate::replication::persistence::entry_identity_at(&tx, last)
                .map_err(io_error)?
                .ok_or_else(|| invalid("snapshot boundary entry unavailable"))?;
            let membership = raft_state(&tx, MEMBERSHIP).map_err(io_error)?;
            let (floor, latest): (i64, i64) = tx
                .query_row(
                    "SELECT floor, latest FROM change_bounds WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(sql)?;
            let header = Header {
                boundary,
                control: crate::replication::control_state(&tx).map_err(io_error)?,
                leader_command: crate::replication::pending(&tx).map_err(io_error)?,
                renewals: crate::replication::renewal::history(&tx).map_err(io_error)?,
                raft_format: crate::database::RAFT_FORMAT,
                installation: identity.installation_id,
                epoch: identity.epoch,
                meta: Meta {
                    last_log_id: Some(last),
                    last_membership: membership
                        .ok_or_else(|| invalid("snapshot requires an applied membership"))?,
                },
                floor: u64::try_from(floor).map_err(|_| invalid("invalid change floor"))?,
                latest: u64::try_from(latest).map_err(|_| invalid("invalid change cursor"))?,
                records: tx
                    .query_row("SELECT count(*) FROM records", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(sql)? as u64,
            };
            let mut file = tempfile::tempfile_in(directory)?;
            {
                let mut out = BufWriter::with_capacity(CHUNK, &mut file);
                out.write_all(MAGIC)?;
                write_frame(&mut out, &[&encode(&header).map_err(io_error)?])?;
                let mut statement = tx
                    .prepare("SELECT key, data FROM records ORDER BY key")
                    .map_err(sql)?;
                let mut rows = statement.query([]).map_err(sql)?;
                while let Some(row) = rows.next().map_err(sql)? {
                    queue.check_cancelled()?;
                    let key = row
                        .get_ref(0)
                        .map_err(sql)?
                        .as_blob()
                        .map_err(|_| invalid("invalid record key"))?;
                    let value = row
                        .get_ref(1)
                        .map_err(sql)?
                        .as_blob()
                        .map_err(|_| invalid("invalid record value"))?;
                    write_frame(
                        &mut out,
                        &[
                            br#"{"type":"record","key":"#,
                            key,
                            br#","value":"#,
                            value,
                            b"}",
                        ],
                    )?;
                    #[cfg(test)]
                    if let Some(fault) = &fault {
                        fault.snapshot(crate::tests::Point::SnapshotBuild)?;
                    }
                }
                let mut statement = tx
                    .prepare("SELECT data FROM changes ORDER BY cursor")
                    .map_err(sql)?;
                let mut rows = statement.query([]).map_err(sql)?;
                while let Some(row) = rows.next().map_err(sql)? {
                    queue.check_cancelled()?;
                    let value = row
                        .get_ref(0)
                        .map_err(sql)?
                        .as_blob()
                        .map_err(|_| invalid("invalid change row"))?;
                    write_frame(&mut out, &[br#"{"type":"change","value":"#, value, b"}"])?;
                }
                out.flush()?;
            }
            finish(&mut file, || queue.check_cancelled())?;
            Ok((
                Snapshot {
                    meta: header.meta,
                    snapshot: file.into(),
                },
                boundary,
            ))
        })
        .await?;
    let publish_db = db.clone();
    db.run(move |handle| {
        Ok((|| {
            let queue = publish_db.snapshot_build();
            queue.check_cancelled()?;
            let tx = handle.connection.transaction().map_err(sql)?;
            let current: Option<Meta> = raft_state(&tx, SNAPSHOT_META).map_err(io_error)?;
            if current
                .as_ref()
                .is_none_or(|current| current.last_log_id < snapshot.meta.last_log_id)
            {
                publish(
                    &tx,
                    &mut snapshot.snapshot,
                    &snapshot.meta,
                    boundary,
                    || queue.check_cancelled(),
                )?;
                #[cfg(test)]
                if let Some(fault) = &handle.fault {
                    fault.snapshot(crate::tests::Point::SnapshotPublish)?;
                }
            }
            queue.check_cancelled()?;
            tx.commit().map_err(sql)?;
            snapshot.snapshot.rewind()?;
            Ok(snapshot)
        })())
    })
    .await
    .map_err(io_error)?
}

fn finish(file: &mut File, check: impl Fn() -> io::Result<()>) -> io::Result<()> {
    let body = file.stream_position()?;
    let size = body
        .checked_add(FOOTER)
        .ok_or_else(|| invalid("snapshot file length overflow"))?;
    let crc = checksum(file, body, check)?;
    file.write_all(&size.to_be_bytes())?;
    file.write_all(&crc.to_be_bytes())
}

fn publish(
    tx: &Connection,
    file: &mut File,
    meta: &Meta,
    boundary: crate::replication::EntryIdentity,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    file.rewind()?;
    tx.execute("DELETE FROM snapshot_chunks", []).map_err(sql)?;
    let mut statement = tx
        .prepare("INSERT INTO snapshot_chunks VALUES (?1, ?2)")
        .map_err(sql)?;
    let mut input = BufReader::with_capacity(CHUNK, &mut *file);
    let mut bytes = [0; CHUNK];
    let mut position = 0;
    loop {
        check()?;
        let count = input.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        statement
            .execute(params![position, &bytes[..count]])
            .map_err(sql)?;
        position += 1;
    }
    save_raft_state(tx, SNAPSHOT_META, meta).map_err(io_error)?;
    save_raft_state(tx, SNAPSHOT_BOUNDARY, &boundary).map_err(io_error)?;
    save_raft_state(tx, SNAPSHOT_SIZE, &file.metadata()?.len()).map_err(io_error)
}

pub(crate) async fn current(db: &Database) -> io::Result<Option<Snapshot>> {
    let identity = db.marker();
    db.snapshot_io(move |reader, directory| {
        let tx = reader.transaction().map_err(sql)?;
        let Some(meta) = raft_state::<Meta>(&tx, SNAPSHOT_META).map_err(io_error)? else {
            return Ok(None);
        };
        let mut file = tempfile::tempfile_in(directory)?;
        let mut statement = tx
            .prepare("SELECT data FROM snapshot_chunks ORDER BY position")
            .map_err(sql)?;
        let mut rows = statement.query([]).map_err(sql)?;
        let mut size = 0;
        while let Some(row) = rows.next().map_err(sql)? {
            let data = row
                .get_ref(0)
                .map_err(sql)?
                .as_blob()
                .map_err(|_| invalid("invalid snapshot chunk"))?;
            size += data.len() as u64;
            if data.len() > CHUNK {
                return Err(invalid("invalid stored snapshot size"));
            }
            file.write_all(data)?;
        }
        let expected: Option<u64> = raft_state(&tx, SNAPSHOT_SIZE).map_err(io_error)?;
        if expected.is_some_and(|expected| size != expected) {
            return Err(invalid("stored snapshot size mismatch"));
        }
        let (header, _) = envelope(
            &mut file,
            identity,
            crate::SnapshotLimits {
                total_bytes: u64::MAX,
                frame_bytes: u64::MAX,
            },
        )?;
        if header.meta != meta {
            return Err(invalid("stored snapshot metadata mismatch"));
        }
        file.rewind()?;
        Ok(Some(Snapshot {
            meta,
            snapshot: file.into(),
        }))
    })
    .await
}

pub(crate) async fn install(
    db: &Database,
    meta: Meta,
    file: impl Into<SnapshotFile>,
) -> io::Result<()> {
    let SnapshotFile { mut file, verified } = file.into();
    let identity = db.marker();
    let limits = db.snapshot_limits();
    // Receive targets must be private and handed over with no live writers.
    let (mut file, header, body, frame_limit) = tokio::task::spawn_blocking(move || {
        let (header, body, frame_limit) = if let Some(verified) = verified {
            let VerifiedSnapshot {
                header,
                body,
                limits,
            } = *verified;
            (header, body, limits.frame_bytes)
        } else {
            let (header, body) = validate(&mut file, identity, limits)?;
            (header, body, limits.frame_bytes)
        };
        if header.meta != meta {
            return Err(invalid("snapshot metadata mismatch"));
        }
        Ok((file, header, body, frame_limit))
    })
    .await
    .map_err(|_| io::Error::other("snapshot validation stopped"))??;
    let gated_db = db.clone();
    db.run(move |handle| {
        Ok((|| {
            let tx = handle.connection.transaction().map_err(sql)?;
            let current = last_applied(&tx).map_err(io_error)?;
            if let Some(current) = current {
                let incoming = header
                    .meta
                    .last_log_id
                    .ok_or_else(|| invalid("missing snapshot position"))?;
                if incoming < current
                    || incoming.index < current.index
                    || (incoming.index == current.index && incoming != current)
                {
                    return Err(invalid(
                        "snapshot is older than or conflicts with applied state",
                    ));
                }
            }
            let change = crate::replication::DurableChange::Snapshot {
                through: header
                    .meta
                    .last_log_id
                    .as_ref()
                    .map(crate::replication::LogPosition::from_log_id)
                    .ok_or_else(|| invalid("missing snapshot position"))?,
            };
            let through = header.meta.last_log_id.unwrap().index;
            if crate::replication::loss_history::pins_in(&tx, 0, through).map_err(io_error)? {
                return Err(invalid(
                    "snapshot cannot resolve a local historical loss pin",
                ));
            }
            crate::replication::loss_retention::installed(&tx, through).map_err(io_error)?;
            crate::replication::loss_history::discard_evidence(&tx, through).map_err(io_error)?;
            crate::raft::authorize_storage(&gated_db, &tx, &change).map_err(io_error)?;
            tx.execute_batch("DELETE FROM records; DELETE FROM changes;")
                .map_err(sql)?;
            #[cfg(test)]
            if let Some(fault) = &handle.fault {
                fault.snapshot(crate::tests::Point::SnapshotInstallStart)?;
            }
            restore(
                &tx,
                &header,
                &mut file,
                body,
                frame_limit,
                #[cfg(test)]
                handle.fault.as_ref(),
            )?;
            crate::replication::save_control_state(&tx, &header.control).map_err(io_error)?;
            crate::replication::save_pending(&tx, &header.leader_command).map_err(io_error)?;
            save_raft_state(&tx, APPLIED, &header.meta.last_log_id.unwrap()).map_err(io_error)?;
            save_raft_state(&tx, MEMBERSHIP, &header.meta.last_membership).map_err(io_error)?;
            crate::replication::renewal::installed(
                &tx,
                &gated_db,
                header.meta.last_log_id.unwrap(),
                &header.meta.last_membership,
                &header.renewals,
            )
            .map_err(io_error)?;
            tx.execute(
                "UPDATE change_bounds SET floor = ?1, latest = ?2 WHERE singleton = 1",
                params![
                    sql_index(header.floor).map_err(io_error)?,
                    sql_index(header.latest).map_err(io_error)?
                ],
            )
            .map_err(sql)?;
            publish(&tx, &mut file, &header.meta, header.boundary, || Ok(()))?;
            #[cfg(test)]
            if let Some(fault) = &handle.fault {
                fault.snapshot(crate::tests::Point::SnapshotPublish)?;
            }
            let held = crate::replication::loss_retention::blocks_compaction(&tx, u64::MAX)
                .map_err(io_error)?;
            tx.commit().map_err(sql)?;
            gated_db.set_loss_prefix_held(held);
            gated_db
                .reconcile_trust(&handle.connection)
                .map_err(io_error)?;
            crate::raft::notify_storage(&gated_db, &change);
            #[cfg(test)]
            if let Some(fault) = &handle.fault {
                fault.snapshot(crate::tests::Point::SnapshotInstalled)?;
            }
            Ok(())
        })())
    })
    .await
    .map_err(io_error)?
}

fn restore(
    tx: &Connection,
    header: &Header,
    file: &mut File,
    body: u64,
    frame_limit: u64,
    #[cfg(test)] fault: Option<&crate::tests::Fault>,
) -> io::Result<()> {
    let mut records = Rows::new(
        tx,
        #[cfg(test)]
        None,
    );
    let mut insert_change = tx
        .prepare("INSERT INTO changes VALUES (?1, ?2)")
        .map_err(sql)?;
    visit(header, file, body, frame_limit, |row| {
        match row {
            Row::Record { key, value } => {
                records.put(key, value).map_err(io_error)?;
            }
            Row::Change { value } => {
                insert_change
                    .execute(params![
                        sql_index(value.cursor.0).map_err(io_error)?,
                        encode(&value).map_err(io_error)?
                    ])
                    .map_err(sql)?;
            }
        }
        #[cfg(test)]
        if let Some(fault) = fault {
            fault.snapshot(crate::tests::Point::SnapshotInstall)?;
        }
        Ok(())
    })
}

fn visit(
    header: &Header,
    file: &mut File,
    body: u64,
    frame_limit: u64,
    mut accept: impl FnMut(Row) -> io::Result<()>,
) -> io::Result<()> {
    file.rewind()?;
    let mut input = BufReader::with_capacity(CHUNK, file).take(body);
    scan_header(&mut input, frame_limit)?;
    let mut previous_key = Vec::new();
    let mut cursor = header.floor;
    let mut changes = false;
    let mut records = 0;
    while input.limit() != 0 {
        let row: Row = read_frame(&mut input, frame_limit)?;
        match &row {
            Row::Record { key, value } => {
                let encoded = encode(key).map_err(io_error)?;
                if changes || encoded <= previous_key || *value == Record::Pruned {
                    return Err(invalid("invalid record ordering or type in snapshot"));
                }
                if *key == RecordKey::Subject(Subject::Installation)
                    && !matches!(value, Record::Resource(Resource::Installation(installation)) if installation.id == header.installation)
                {
                    return Err(invalid("snapshot installation row does not match header"));
                }
                // Admission never writes more ordinary reservations than the
                // limit, so a snapshot cannot add them. Failover claims are
                // exempt; their stored provenance must have a claim's shape, so
                // an ordinary reservation cannot be relabelled to escape the
                // count.
                if let Record::CapacityLedger(ledger) = value {
                    if ledger.reservations.iter().any(|(workload, reservation)| {
                        *workload != reservation.workload_id || reservation.check_shape().is_err()
                    }) {
                        return Err(invalid("snapshot ledger holds an invalid reservation"));
                    }
                    if ledger.ordinary_reservations() > MAX_NODE_RESERVATIONS {
                        return Err(invalid(
                            "snapshot ledger exceeds the node reservation limit",
                        ));
                    }
                }
                previous_key = encoded;
                records += 1;
            }
            Row::Change { value } => {
                changes = true;
                cursor += 1;
                if value.cursor.0 != cursor || cursor > header.latest {
                    return Err(invalid("invalid change ordering in snapshot"));
                }
            }
        }
        accept(row)?;
    }
    if records != header.records {
        return Err(invalid("snapshot record count does not match header"));
    }
    if cursor != header.latest {
        return Err(invalid(
            "snapshot changes do not cover the retained cursor window",
        ));
    }
    Ok(())
}

#[test]
fn format_version_is_checked_independently_of_checksum() {
    let identity = StoreMarker {
        installation_id: Uuid::nil(),
        node_id: Uuid::nil(),
        epoch: 1,
    };
    let mut image = tempfile::tempfile().unwrap();
    let body = b"CNVSNP99";
    image.write_all(body).unwrap();
    let crc = checksum(&mut image, body.len() as u64, || Ok(())).unwrap();
    image
        .write_all(&(body.len() as u64 + FOOTER).to_be_bytes())
        .unwrap();
    image.write_all(&crc.to_be_bytes()).unwrap();
    let error = validate(&mut image, identity, crate::SnapshotLimits::default())
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "unsupported snapshot format");

    image.rewind().unwrap();
    image.write_all(b"123456789").unwrap();
    assert_eq!(
        checksum(&mut image, 9, || Ok(())).unwrap(),
        0x6C40_DF5F_0B49_7347
    );

    for earlier in [
        b"CNVSNP01",
        b"CNVSNP02",
        b"CNVSNP03",
        b"CNVSNP04",
        b"CNVSNP05",
        b"CNVSNP27",
        b"CNVSNP28",
        b"CNVSNP29",
        b"CNVSNP30",
        b"CNVSNP31",
        b"CNVSNP32",
        b"CNVSNP33",
        b"CNVSNP34",
        b"CNVSNP35",
        b"CNVSNP36",
        b"CNVSNP37",
        b"CNVSNP38",
        b"CNVSNP39",
        b"CNVSNP40",
        b"CNVSNP41",
        b"CNVSNP06",
        b"CNVSNP07",
        b"CNVSNP08",
        b"CNVSNP09",
        b"CNVSNP10",
        b"CNVSNP11",
        b"CNVSNP12",
        b"CNVSNP13",
        b"CNVSNP14",
        b"CNVSNP15",
    ] {
        let mut legacy = tempfile::tempfile().unwrap();
        legacy.write_all(earlier).unwrap();
        finish(&mut legacy, || Ok(())).unwrap();
        assert_eq!(
            validate(&mut legacy, identity, crate::SnapshotLimits::default())
                .err()
                .unwrap()
                .to_string(),
            "unsupported snapshot format"
        );
    }
}

#[test]
fn snapshot_retry_delay_grows_and_caps() {
    let seconds = (1..=7)
        .map(|failures| retry_delay(failures).as_secs())
        .collect::<Vec<_>>();
    assert_eq!(seconds, [5, 10, 20, 40, 80, 120, 120]);
    assert_eq!(retry_delay(u32::MAX), Duration::from_secs(120));
}

#[tokio::test]
async fn preflight_rejects_malformed_bodies_with_valid_checksums() {
    use crate::{
        tests::{bootstrap, create},
        SnapshotLimits,
    };
    let dir = tempfile::tempdir().unwrap();
    let store = create(&dir.path().join("store.db")).await;
    bootstrap(&store).await;
    let before = store.health().await.unwrap().last_applied;
    let mut image = build(&store.database).await.unwrap();
    let limits = SnapshotLimits::default();
    let (header, size) = envelope(&mut image.snapshot, store.marker(), limits).unwrap();
    let mut records = Vec::new();
    let mut changes = Vec::new();
    visit(
        &header,
        &mut image.snapshot,
        size,
        limits.frame_bytes,
        |row| {
            match row {
                Row::Record { .. } => records.push(encode(&row).unwrap()),
                Row::Change { .. } => changes.push(encode(&row).unwrap()),
            }
            Ok(())
        },
    )
    .unwrap();
    store
        .database
        .run(|handle| {
            handle
                .connection
                .execute_batch(
                    "CREATE TEMP TRIGGER refuse_snapshot_write BEFORE DELETE ON records
             BEGIN SELECT RAISE(ABORT, 'snapshot tried to write before validation'); END;",
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

    let mut incompatible = tempfile::tempfile().unwrap();
    incompatible.write_all(MAGIC).unwrap();
    let wrong = Header {
        raft_format: crate::database::RAFT_FORMAT - 1,
        meta: header.meta.clone(),
        control: header.control.clone(),
        leader_command: header.leader_command.clone(),
        renewals: header.renewals.clone(),
        ..header
    };
    write_frame(&mut incompatible, &[&encode(&wrong).unwrap()]).unwrap();
    for row in records.iter().chain(&changes) {
        write_frame(&mut incompatible, &[row]).unwrap();
    }
    finish(&mut incompatible, || Ok(())).unwrap();
    assert_eq!(
        install(&store.database, image.meta.clone(), incompatible)
            .await
            .unwrap_err()
            .to_string(),
        "incompatible snapshot store format"
    );
    assert_eq!(store.health().await.unwrap().last_applied, before);

    let mut invalid_control = serde_json::to_value(&header).unwrap();
    invalid_control["control"]["endpoint_overrides"] = serde_json::json!({
        "ffffffff-ffff-ffff-ffff-ffffffffffff": {
            "replication": ["127.0.0.1:8080"],
            "enrolment": [],
            "api": null
        }
    });
    let mut tampered = tempfile::tempfile().unwrap();
    tampered.write_all(MAGIC).unwrap();
    write_frame(&mut tampered, &[&encode(&invalid_control).unwrap()]).unwrap();
    for row in records.iter().chain(&changes) {
        write_frame(&mut tampered, &[row]).unwrap();
    }
    finish(&mut tampered, || Ok(())).unwrap();
    assert_eq!(
        install(&store.database, image.meta.clone(), tampered)
            .await
            .unwrap_err()
            .to_string(),
        "invalid snapshot control state"
    );
    assert_eq!(store.health().await.unwrap().last_applied, before);

    for (record_rows, change_rows, expected) in [
        (
            &[b"broken JSON".to_vec()][..],
            &changes[..],
            "invalid snapshot frame data",
        ),
        (
            &[records[0].clone(), records[0].clone()][..],
            &changes[..],
            "invalid record ordering or type in snapshot",
        ),
        (
            &records[..1],
            &changes[..],
            "snapshot record count does not match header",
        ),
        (
            &records[..],
            &changes[1..],
            "invalid change ordering in snapshot",
        ),
        (
            &records[..],
            &changes[..changes.len() - 1],
            "snapshot changes do not cover the retained cursor window",
        ),
    ] {
        let mut malformed = tempfile::tempfile().unwrap();
        malformed.write_all(MAGIC).unwrap();
        write_frame(&mut malformed, &[&encode(&header).unwrap()]).unwrap();
        for row in record_rows.iter().chain(change_rows) {
            write_frame(&mut malformed, &[row]).unwrap();
        }
        finish(&mut malformed, || Ok(())).unwrap();
        envelope(&mut malformed, store.marker(), limits).unwrap();
        assert_eq!(
            validate(&mut malformed, store.marker(), limits)
                .err()
                .unwrap()
                .to_string(),
            expected
        );
        assert_eq!(
            install(&store.database, image.meta.clone(), malformed)
                .await
                .unwrap_err()
                .to_string(),
            expected
        );
        assert_eq!(store.health().await.unwrap().last_applied, before);
    }

    store.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "uses several GiB of scratch disk to exercise the former hard caps"]
async fn builds_above_the_old_snapshot_and_frame_caps() {
    use crate::{
        tests::{bootstrap, create},
        SnapshotLimits,
    };
    use canaveral_domain::{Collection, Object, Organisation, OrganisationState, OwnerSetup};
    let dir = tempfile::tempdir().unwrap();
    let store = create(&dir.path().join("store.db")).await;
    bootstrap(&store).await;
    store
        .database
        .run(|handle| {
            // Write valid typed rows directly because the public API limits name sizes.
            let tx = handle.connection.transaction().unwrap();
            let mut rows = Rows::new(&tx, None);
            let mut organisation = Organisation {
                id: Uuid::nil(),
                name: "L".repeat(MAX_FRAME as usize + 1024 * 1024),
                state: OrganisationState::Active,
                created_at: 10,
                version: 1,
                member_count: 0,
                project_count: 0,
                owner_setup: OwnerSetup::Complete,
            };
            for id in 1..=16 {
                organisation.id = Uuid::from_u128(id);
                rows.put(
                    RecordKey::Subject(Subject::Object(Object {
                        collection: Collection::Organisations,
                        id: organisation.id,
                    })),
                    Record::Resource(Resource::Organisation(organisation.clone())),
                )
                .unwrap();
            }
            tx.commit().unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let mut image = build(&store.database).await.unwrap();
    let size = image.snapshot.metadata().unwrap().len();
    assert!(size > MAX_BYTES);
    let health = store.health().await.unwrap();
    assert_eq!(health.snapshot_size_bytes, Some(size));
    assert_eq!(health.snapshot_install_limit_bytes, MAX_BYTES);
    assert!(health.snapshot_approaching_limit);
    assert_eq!(
        validate(
            &mut image.snapshot,
            store.marker(),
            SnapshotLimits::default()
        )
        .err()
        .unwrap()
        .to_string(),
        "invalid snapshot size"
    );
    let limits = SnapshotLimits {
        total_bytes: 2 * size,
        frame_bytes: MAX_FRAME,
    };
    store.set_snapshot_limits(limits);
    assert!(!store.health().await.unwrap().snapshot_approaching_limit);
    assert_eq!(
        install(&store.database, image.meta, image.snapshot)
            .await
            .unwrap_err()
            .to_string(),
        "invalid snapshot frame length"
    );
    assert!(store.health().await.unwrap().raft_running);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn install_refuses_an_image_in_the_earlier_format() {
    use crate::{
        tests::{bootstrap, create},
        SqliteStore,
    };
    let dir = tempfile::tempdir().unwrap();
    let source = create(&dir.path().join("store.db")).await;
    bootstrap(&source).await;
    let mut built = build(&source.database).await.unwrap();
    // The same body under a given format identifier, with a valid footer.
    let reframe = |file: &mut File, magic: &[u8; 8]| {
        file.rewind().unwrap();
        let mut image = tempfile::tempfile().unwrap();
        io::copy(file, &mut image).unwrap();
        let body = image.metadata().unwrap().len() - FOOTER;
        image.set_len(body).unwrap();
        image.rewind().unwrap();
        image.write_all(magic).unwrap();
        image.seek(SeekFrom::Start(body)).unwrap();
        finish(&mut image, || Ok(())).unwrap();
        image.rewind().unwrap();
        image
    };
    let receiver_dir = tempfile::tempdir().unwrap();
    let receiver = SqliteStore::create_empty_member(
        receiver_dir.path().join("store.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        },
    )
    .await
    .unwrap();
    for magic in [
        b"CNVSNP04",
        b"CNVSNP05",
        b"CNVSNP27",
        b"CNVSNP28",
        b"CNVSNP29",
        b"CNVSNP30",
        b"CNVSNP31",
        b"CNVSNP32",
        b"CNVSNP33",
        b"CNVSNP34",
        b"CNVSNP35",
        b"CNVSNP36",
        b"CNVSNP37",
        b"CNVSNP38",
        b"CNVSNP39",
        b"CNVSNP40",
        b"CNVSNP41",
    ] {
        let earlier = reframe(&mut built.snapshot, magic);
        let error = install(&receiver.database, built.meta.clone(), earlier)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "unsupported snapshot format");
        assert_eq!(receiver.health().await.unwrap().last_applied, None);
        assert!(current(&receiver.database).await.unwrap().is_none());
    }
    // Only the identifier made the difference.
    let same = reframe(&mut built.snapshot, MAGIC);
    install(&receiver.database, built.meta, same).await.unwrap();
    assert!(current(&receiver.database).await.unwrap().is_some());
    receiver.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn populated_ephemeral_snapshot_round_trips_and_refuses_older_format() {
    use crate::tests::{
        assert_same_snapshot, bootstrap, command, copy_snapshot, create, operator,
        seed_ephemeral_queue,
    };
    use canaveral_domain::{
        Actor, Applied, Collection, CredentialKind, EphemeralPolicy, EphemeralPreemption,
        EphemeralScope, EphemeralState, LeaseScope, LeaseTarget, Mutation, Outcome, Query,
        QueryKind, Store, View,
    };

    let directory = tempfile::tempdir().unwrap();
    let source = create(&directory.path().join("store.db")).await;
    bootstrap(&source).await;
    let (node, project, _, spec) = seed_ephemeral_queue(&source).await;
    let lease_id = Uuid::from_u128(110);
    let waiting_id = Uuid::from_u128(111);
    let refused_id = Uuid::from_u128(112);
    let View::EphemeralAdmission(Some(expected)) = source
        .read(Query {
            actor: Actor::Node(node),
            at: 0,
            kind: QueryKind::PlanEphemeralAdmission,
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing candidate")
    };
    let scope = LeaseScope {
        project,
        request_id: expected.request_id,
        lease_id,
    };
    let token = CredentialKind::LeaseKey.generate().unwrap();
    let verifier = CredentialKind::LeaseKey.verifier(&token).unwrap();
    for (index, (actor, mutation)) in [
        (
            operator(),
            Mutation::SetEphemeralCeiling {
                organisation_id: project.organisation_id,
                policy: EphemeralPolicy::default(),
            },
        ),
        (
            operator(),
            Mutation::SetEphemeralPolicy {
                scope: EphemeralScope::Project { project },
                policy: EphemeralPolicy {
                    max_queue_seconds: 90,
                    ..Default::default()
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::AdmitEphemeral { expected, lease_id },
        ),
        (
            operator(),
            Mutation::IssueLeaseKey {
                scope,
                // The seeded request is the project's first.
                generation: 1,
                previous: None,
                verifier,
            },
        ),
        (
            Actor::Node(node),
            Mutation::ReadyEphemeral {
                project,
                request_id: scope.request_id,
                generation: 1,
                lease_id,
            },
        ),
        (
            operator(),
            Mutation::SubmitEphemeral {
                project,
                request_id: waiting_id,
                spec: canaveral_domain::EphemeralSpec {
                    priority: 7,
                    ..spec.clone()
                },
            },
        ),
        (
            operator(),
            Mutation::SubmitEphemeral {
                project,
                request_id: refused_id,
                spec: canaveral_domain::EphemeralSpec {
                    resources: canaveral_domain::Resources {
                        cpu_millicores: 101,
                        ..spec.resources
                    },
                    ..spec.clone()
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::NoticeEphemeralPreemption {
                trigger: EphemeralPreemption::HigherPriority {
                    project,
                    request_id: waiting_id,
                    // The project's second request: the seeded one is first.
                    generation: 2,
                },
            },
        ),
        (
            Actor::Internal,
            Mutation::AdvanceClock {
                expected_at: 10,
                elapsed_seconds: 1,
            },
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let Outcome::V1(outcome) = source
            .propose(command(actor, index as u64 + 500, None, mutation))
            .await
            .unwrap();
        assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
    }
    let mut image = build(&source.database).await.unwrap();
    let limits = crate::SnapshotLimits::default();
    let (header, size) = envelope(&mut image.snapshot, source.marker(), limits).unwrap();
    let mut entries = Vec::new();
    let mut present = std::collections::BTreeSet::new();
    visit(
        &header,
        &mut image.snapshot,
        size,
        limits.frame_bytes,
        |row| {
            if let Row::Record { ref key, ref value } = row {
                let item = match (key, value) {
                    (RecordKey::LeaseCredential(object), Record::LeaseCredential(_))
                        if object.id == scope.request_id =>
                    {
                        Some("lease-key")
                    }
                    (RecordKey::EphemeralQueue, _) => Some("queue"),
                    (RecordKey::EphemeralUsage(_), _) => Some("usage"),
                    (RecordKey::EphemeralShapeCount(_), Record::EphemeralShapeCount(1)) => {
                        Some("shape-count")
                    }
                    (RecordKey::EphemeralShapeId { .. }, Record::EphemeralShapeId(_)) => {
                        Some("shape-id")
                    }
                    (RecordKey::EphemeralGeneration(_), Record::EphemeralGeneration(n))
                        if *n >= 1 =>
                    {
                        Some("generation")
                    }
                    (RecordKey::EphemeralService(_), _) => Some("service"),
                    (RecordKey::EphemeralPolicy(_), _) => Some("policy"),
                    (RecordKey::EphemeralCeiling(_), _) => Some("ceiling"),
                    (RecordKey::EphemeralHistory(_), _) => Some("history"),
                    (RecordKey::EphemeralRefusals(_), _) => Some("refusals"),
                    (RecordKey::EphemeralAssignment(id), _) if *id == lease_id => {
                        Some("assignment")
                    }
                    (RecordKey::EphemeralHold(_), _) => Some("hold"),
                    (RecordKey::EphemeralTrigger(_), _) => Some("trigger"),
                    (RecordKey::Maintenance, Record::Maintenance(clock)) if clock.at == 11 => {
                        Some("clock")
                    }
                    (RecordKey::Subject(Subject::Object(object)), value) => match object.collection
                    {
                        Collection::EphemeralWaiting => Some("waiting-index"),
                        Collection::EphemeralRank { .. } => Some("rank-index"),
                        Collection::EphemeralPriority { .. } => Some("priority-index"),
                        Collection::EphemeralShapes { .. } => Some("fit-shape-index"),
                        Collection::EphemeralShapeQueue { .. } => Some("fit-shape-fifo"),
                        Collection::EphemeralTerminal => Some("terminal-index"),
                        Collection::EphemeralHoldDeadline => Some("hold-index"),
                        Collection::Ephemeral { .. } => match value {
                            Record::Resource(Resource::Ephemeral(request))
                                if request.state == EphemeralState::PreemptionNotice
                                    && request.lease.is_some_and(|lease| lease.id == lease_id) =>
                            {
                                Some("lease")
                            }
                            Record::Resource(Resource::Ephemeral(request))
                                if request.id == waiting_id
                                    && request.state == EphemeralState::Waiting =>
                            {
                                Some("waiting")
                            }
                            Record::Resource(Resource::Ephemeral(request))
                                if request.id == refused_id
                                    && request.state == EphemeralState::Refused =>
                            {
                                Some("refused")
                            }
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                };
                present.extend(item);
            }
            let encoded = encode(&row).unwrap();
            assert!(!encoded
                .windows(token.len())
                .any(|window| window == token.as_bytes()));
            entries.push(encoded);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        present,
        [
            "queue",
            "usage",
            "shape-count",
            "shape-id",
            "generation",
            "service",
            "policy",
            "ceiling",
            "history",
            "refusals",
            "assignment",
            "hold",
            "trigger",
            "clock",
            "waiting-index",
            "rank-index",
            "priority-index",
            "fit-shape-index",
            "fit-shape-fifo",
            "terminal-index",
            "hold-index",
            "lease",
            "lease-key",
            "waiting",
            "refused",
        ]
        .into_iter()
        .collect()
    );

    let destination = tempfile::tempdir().unwrap();
    let receiver = crate::SqliteStore::create_empty_member(
        destination.path().join("store.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        },
    )
    .await
    .unwrap();
    install(
        &receiver.database,
        image.meta.clone(),
        copy_snapshot(&mut image.snapshot),
    )
    .await
    .unwrap();
    let mut restored = build(&receiver.database).await.unwrap();
    assert_same_snapshot(&mut image.snapshot, &mut restored.snapshot);
    let restored_target = receiver
        .database
        .snapshot(move |rows| {
            canaveral_domain::read_view(
                rows,
                Query {
                    actor: Actor::Internal,
                    at: 0,
                    kind: QueryKind::LeaseTarget { scope, verifier },
                },
            )
        })
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(
        restored_target,
        View::LeaseTarget(LeaseTarget { scope, node })
    );

    receiver
        .database
        .run(|handle| {
            handle
                .connection
                .execute_batch(
                    "CREATE TEMP TRIGGER refuse_snapshot_write BEFORE DELETE ON records
             BEGIN SELECT RAISE(ABORT, 'snapshot tried to write before validation'); END;",
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    // The same populated body under the previous snapshot format.
    let mut wrong = tempfile::tempfile().unwrap();
    wrong.write_all(b"CNVSNP04").unwrap();
    write_frame(&mut wrong, &[&encode(&header).unwrap()]).unwrap();
    for row in entries {
        write_frame(&mut wrong, &[&row]).unwrap();
    }
    finish(&mut wrong, || Ok(())).unwrap();
    assert_eq!(
        install(&receiver.database, image.meta.clone(), wrong)
            .await
            .unwrap_err()
            .to_string(),
        "unsupported snapshot format"
    );
    let mut unchanged = current(&receiver.database).await.unwrap().unwrap();
    assert_same_snapshot(&mut image.snapshot, &mut unchanged.snapshot);
    let mut rebuilt = build(&receiver.database).await.unwrap();
    assert_same_snapshot(&mut image.snapshot, &mut rebuilt.snapshot);
    receiver.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn permanent_snapshot_round_trips_observations_permits_and_tombstones() {
    use crate::tests::{
        assert_same_snapshot, bootstrap, command, copy_snapshot, create, operator,
        seed_ephemeral_queue,
    };
    use canaveral_domain::{
        Actor, Applied, Collection, HostRole, Mutation, NodeBudgets, NodeRoles, NodeTenancy,
        Object, Outcome, PermanentHold, PermanentKind, PermanentManager, PermanentObservation,
        PermanentObservationState, PermanentRunUpdate, PermanentSpec, PermanentState,
        PermanentWork, Query, QueryKind, ReplicaReport, ReplicaState, Resources, Store, View,
    };

    let directory = tempfile::tempdir().unwrap();
    let source = create(&directory.path().join("store.db")).await;
    bootstrap(&source).await;
    let (node, project, _, _) = seed_ephemeral_queue(&source).await;
    let View::Resource(Resource::Node(host)) = source
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LocalNode {
                node_id: node.node_id,
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        unreachable!()
    };
    let route = |id| Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Route,
        },
        id: Uuid::from_u128(id),
    };
    let active = route(120);
    let tombstone = route(121);
    let spec: PermanentSpec = serde_json::from_value(serde_json::json!({
        "schemaVersion": 1, "name": "fixture",
        "workload": {"kind": "route", "config": {
            "listener": {"kind": "tcp", "port": 8080},
            "backend": {"kind": "service", "serviceId": Uuid::from_u128(119), "port": "http"},
            "audience": "mesh_only"
        }}
    }))
    .unwrap();
    for (index, (actor, version, mutation)) in [
        (
            operator(),
            Some(host.version),
            Mutation::ConfigureNode {
                node,
                name: None,
                tenancy: Some(NodeTenancy::Dedicated {
                    organisation_id: project.organisation_id,
                }),
                roles: Some(NodeRoles {
                    control: true,
                    host: [HostRole::Vm, HostRole::Ingress, HostRole::Container]
                        .into_iter()
                        .collect(),
                }),
                budgets: Some(NodeBudgets {
                    permanent: Resources {
                        cpu_millicores: 100,
                        ..Default::default()
                    },
                    ..host.cluster.budgets
                }),
            },
        ),
        (
            operator(),
            None,
            Mutation::CreatePermanent {
                object: active,
                spec: Box::new(spec.clone()),
                manager: PermanentManager::Direct,
            },
        ),
        (
            Actor::Node(node),
            None,
            Mutation::PermitPermanentReport {
                object: active,
                replica: 0,
                generation: 1,
                node,
            },
        ),
        (
            Actor::Node(node),
            None,
            Mutation::ReportPermanent {
                object: active,
                report: ReplicaReport {
                    permit_id: 1,
                    replica: 0,
                    generation: 1,
                    sequence: 1,
                    state: ReplicaState::Uncertain,
                    exits: 0,
                    restarts: 0,
                    stop_evidence: None,
                },
            },
        ),
        (
            operator(),
            None,
            Mutation::CreatePermanent {
                object: tombstone,
                spec: Box::new(spec),
                manager: PermanentManager::Direct,
            },
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let Outcome::V1(outcome) = source
            .propose(command(actor, 1_000 + index as u64, version, mutation))
            .await
            .unwrap();
        assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
    }
    let Outcome::V1(Applied::PermanentPermit(permit)) = source
        .propose(command(
            Actor::Node(node),
            1_080,
            None,
            Mutation::PermitPermanentReport {
                object: tombstone,
                node,
                replica: 0,
                generation: 1,
            },
        ))
        .await
        .unwrap()
    else {
        panic!("cleanup fixture permit refused")
    };
    let cleanup = PermanentWork {
        object: tombstone,
        replica: 0,
        permit,
    };
    for (offset, (actor, version, mutation)) in [
        (
            Actor::Node(node),
            None,
            Mutation::UpdatePermanentRun {
                work: cleanup,
                update: PermanentRunUpdate::Track { retiring: false },
            },
        ),
        (
            Actor::Node(node),
            None,
            Mutation::FencePermanentExecution {
                object: tombstone,
                replica: 0,
                permit_id: permit.id,
            },
        ),
        (
            operator(),
            Some(1),
            Mutation::DeletePermanent { object: tombstone },
        ),
        (
            Actor::Node(node),
            None,
            Mutation::ConfirmPermanentRemoval { object: tombstone },
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let Outcome::V1(outcome) = source
            .propose(command(actor, 1_081 + offset as u64, version, mutation))
            .await
            .unwrap();
        assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
    }
    assert_eq!(
        source
            .propose(command(
                Actor::Node(node),
                1_090,
                None,
                Mutation::FencePermanentExecution {
                    object: active,
                    replica: 0,
                    permit_id: 1
                }
            ))
            .await
            .unwrap(),
        Applied::Empty.into()
    );
    let (vm, service) = (Uuid::from_u128(122), Uuid::from_u128(123));
    let resources =
        serde_json::json!({"cpuMillicores":25,"memoryBytes":0,"diskBytes":0,"gpuMemoryBytes":0});
    let image_ref = serde_json::json!({"id":Uuid::from_u128(1)});
    let specs = [
        (
            vm,
            PermanentKind::Vm,
            serde_json::json!({"kind":"vm","config":{"architecture":"aarch64","resources":resources,
            "boot":{"platform":"linux","image":image_ref},"volumes":[],"secrets":[]}}),
        ),
        (
            service,
            PermanentKind::Service,
            serde_json::json!({"kind":"service","config":{"architecture":"aarch64","replicas":2,
            "containers":[{"name":"web","image":image_ref,"resources":resources,"ports":[],"healthCheck":null,
                "restartPolicy":"always","volumes":[],"secrets":[]}]}}),
        ),
    ];
    let mut replay = None;
    let mut service_permit = None;
    for (offset, (id, resource_kind, workload)) in specs.into_iter().enumerate() {
        let object = Object {
            collection: Collection::Permanent {
                project,
                resource_kind,
            },
            id,
        };
        let spec: PermanentSpec = serde_json::from_value(
            serde_json::json!({"name":"fixture","schemaVersion":1,"workload":workload}),
        )
        .unwrap();
        let base = 1_100 + offset as u64 * 10;
        let create = command(
            operator(),
            base,
            None,
            Mutation::CreatePermanent {
                object,
                spec: Box::new(spec.clone()),
                manager: PermanentManager::Direct,
            },
        );
        let result = source.propose(create.clone()).await.unwrap();
        assert!(matches!(result, Outcome::V1(Applied::Resource(_))));
        if id == vm {
            replay = Some((create, result));
        }
        let View::CapacityLedger(ledger) = source
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind: QueryKind::CapacityLedger { node },
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            unreachable!()
        };
        let result = source
            .propose(command(
                Actor::Node(node),
                base + 1,
                None,
                Mutation::AssignPermanent {
                    node,
                    expected_revision: ledger.revision,
                    object,
                    replica: 0,
                    generation: 1,
                },
            ))
            .await
            .unwrap();
        assert!(
            matches!(result, Outcome::V1(Applied::Resource(_))),
            "{result:?}"
        );
        let Outcome::V1(Applied::PermanentPermit(permit)) = source
            .propose(command(
                Actor::Node(node),
                base + 2,
                None,
                Mutation::PermitPermanentReport {
                    object,
                    node,
                    replica: 0,
                    generation: 1,
                },
            ))
            .await
            .unwrap()
        else {
            panic!("permit refused")
        };
        assert!(matches!(
            source
                .propose(command(
                    Actor::Node(node),
                    base + 3,
                    None,
                    Mutation::ReportPermanent {
                        object,
                        report: ReplicaReport {
                            permit_id: permit.id,
                            replica: 0,
                            generation: 1,
                            sequence: 1,
                            state: ReplicaState::Starting,
                            exits: 0,
                            restarts: 0,
                            stop_evidence: None
                        },
                    }
                ))
                .await
                .unwrap(),
            Outcome::V1(Applied::Resource(_))
        ));
        if id == vm {
            let work = PermanentWork {
                object,
                replica: 0,
                permit,
            };
            for (offset, update) in [
                PermanentRunUpdate::Track { retiring: false },
                PermanentRunUpdate::MarkDispatched {
                    operation_id: Uuid::from_u128(211),
                    unstarted: false,
                },
                PermanentRunUpdate::Observe(PermanentObservation {
                    sequence: 1,
                    exits: 1,
                    restarts: 0,
                    state: PermanentObservationState::Exited {
                        container: None,
                        failed: true,
                        pending_hold: None,
                    },
                    uncertain_if_live: false,
                }),
                PermanentRunUpdate::Observe(PermanentObservation {
                    sequence: 2,
                    exits: 1,
                    restarts: 0,
                    state: PermanentObservationState::Absent,
                    uncertain_if_live: true,
                }),
            ]
            .into_iter()
            .enumerate()
            {
                let Outcome::V1(outcome) = source
                    .propose(command(
                        Actor::Node(node),
                        base + 4 + offset as u64,
                        None,
                        Mutation::UpdatePermanentRun { work, update },
                    ))
                    .await
                    .unwrap();
                assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
            }
        }
        if id == service {
            service_permit = Some(permit);
            let work = PermanentWork {
                object,
                replica: 0,
                permit,
            };
            for (offset, update) in [
                PermanentRunUpdate::Track { retiring: false },
                PermanentRunUpdate::MarkDispatched {
                    operation_id: Uuid::from_u128(212),
                    unstarted: false,
                },
                PermanentRunUpdate::Observe(PermanentObservation {
                    sequence: 1,
                    exits: 0,
                    restarts: 0,
                    state: PermanentObservationState::Running { ready: true },
                    uncertain_if_live: true,
                }),
                PermanentRunUpdate::Observe(PermanentObservation {
                    sequence: 2,
                    exits: 1,
                    restarts: 0,
                    state: PermanentObservationState::Exited {
                        container: Some(0),
                        failed: true,
                        pending_hold: None,
                    },
                    uncertain_if_live: true,
                }),
            ]
            .into_iter()
            .enumerate()
            {
                let Outcome::V1(outcome) = source
                    .propose(command(
                        Actor::Node(node),
                        1_200 + offset as u64,
                        None,
                        Mutation::UpdatePermanentRun { work, update },
                    ))
                    .await
                    .unwrap();
                assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
            }
            let View::PermanentExecution(view) = source
                .read(Query {
                    actor: Actor::Node(node),
                    at: 0,
                    kind: QueryKind::PermanentExecution { object, replica: 0 },
                })
                .await
                .unwrap()
                .unwrap()
                .value
            else {
                panic!("missing service execution");
            };
            let Outcome::V1(Applied::Resource(updated)) = source
                .propose(command(
                    operator(),
                    1_204,
                    Some(view.resource.version),
                    Mutation::EditPermanent {
                        object,
                        patch: serde_json::json!({"workload":{"config":{"replicas":1}}}),
                        manager: PermanentManager::Direct,
                    },
                ))
                .await
                .unwrap()
            else {
                panic!("scale-down was refused");
            };
            let Resource::Permanent(updated) = updated else {
                unreachable!()
            };
            assert!(matches!(
                source
                    .propose(command(
                        operator(),
                        base + 4,
                        Some(updated.version),
                        Mutation::DeletePermanent { object }
                    ))
                    .await
                    .unwrap(),
                Outcome::V1(Applied::Resource(_))
            ));
            let work = PermanentWork {
                object,
                replica: 0,
                permit,
            };
            for (offset, update) in [
                PermanentRunUpdate::Track { retiring: true },
                PermanentRunUpdate::Hold(PermanentHold::Destroy),
            ]
            .into_iter()
            .enumerate()
            {
                let Outcome::V1(outcome) = source
                    .propose(command(
                        Actor::Node(node),
                        base + 5 + offset as u64,
                        None,
                        Mutation::UpdatePermanentRun { work, update },
                    ))
                    .await
                    .unwrap();
                assert!(!matches!(outcome, Applied::Rejected(_)), "{outcome:?}");
            }
        }
    }
    let service_permit = service_permit.unwrap();
    let View::Clock(clock) = source
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Clock,
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing committed clock");
    };
    let mut image = build(&source.database).await.unwrap();
    let mut magic = [0; 8];
    image.snapshot.rewind().unwrap();
    image.snapshot.read_exact(&mut magic).unwrap();
    assert_eq!(&magic, b"CNVSNP42");
    let limits = crate::SnapshotLimits::default();
    let (header, bytes) = envelope(&mut image.snapshot, source.marker(), limits).unwrap();
    assert_eq!(header.raft_format, crate::database::RAFT_FORMAT);
    let mut present = std::collections::BTreeSet::new();
    visit(
        &header,
        &mut image.snapshot,
        bytes,
        limits.frame_bytes,
        |row| {
            if let Row::Record { key, value } = row {
                match (key, value) {
                    (RecordKey::PermanentExecutionFence(1), Record::ExecutionRevision(1)) => {
                        present.insert("fence");
                    }
                    (RecordKey::PermanentPermitSequence, Record::ExecutionRevision(4)) => {
                        present.insert("permit-sequence");
                    }
                    (RecordKey::AssignmentRevision(_), Record::ExecutionRevision(revision))
                        if revision > 0 =>
                    {
                        present.insert("reservation-instance");
                    }
                    (RecordKey::PermanentReservation(_), Record::PermanentReservation(value))
                        if value.object.id == vm && value.node == node && value.generation == 1 =>
                    {
                        present.insert("declarative-reservation");
                    }
                    (
                        RecordKey::Subject(Subject::Object(index)),
                        Record::PermanentObject(object),
                    ) if index.collection == Collection::PermanentReconcile && object.id == vm => {
                        present.insert("reconcile-index");
                    }
                    (RecordKey::Subject(Subject::Object(index)), Record::PermanentWork(work))
                        if index.collection == (Collection::PermanentRuns { node })
                            && work.object.id == service =>
                    {
                        present.insert("run-index");
                    }
                    (
                        RecordKey::Subject(Subject::Object(index)),
                        Record::PermanentCleanupRun {
                            run,
                            revision,
                            reported,
                        },
                    ) if index.collection == (Collection::PermanentRuns { node })
                        && index.id == Uuid::from_u128(permit.id.into())
                        && run.work == cleanup
                        && run.retiring
                        && revision == 3
                        && !reported =>
                    {
                        present.insert("cleanup-run-index");
                    }
                    (RecordKey::PermanentRestart(object, 0), Record::PermanentRestart(restart))
                        if object.id == vm
                            && restart.generation == 1
                            && restart.attempts == 1
                            && restart.retry_at.is_some() =>
                    {
                        present.insert("restart-gate");
                    }
                    (RecordKey::PermanentRuns(object), Record::PermanentRuns(runs))
                        if object.id == vm
                            && runs.iter().any(|run| {
                                run.sample.is_some_and(|sample| {
                                    sample.sequence == 2
                                        && sample.state == PermanentObservationState::Absent
                                }) && run.exit.is_some_and(|exit| exit.count == 1 && exit.restart)
                                    && run.first_dispatch == Some(Uuid::from_u128(211))
                            }) =>
                    {
                        present.insert("accepted-sample-and-exit");
                    }
                    (RecordKey::PermanentRuns(object), Record::PermanentRuns(runs))
                        if object.id == service
                            && runs
                                .iter()
                                .any(|run| run.hold == Some(PermanentHold::Destroy)) =>
                    {
                        present.insert("held-cleanup");
                    }
                    (RecordKey::ServiceHealth(id), Record::ServiceHealth(health))
                        if id == service_permit.id
                            && serde_json::to_value(&health).unwrap()["observed_at"] == clock =>
                    {
                        present.insert("service-health");
                    }
                    (RecordKey::ServiceReplicaSpan(object), Record::ServiceReplicaSpan(2))
                        if object.id == service =>
                    {
                        present.insert("service-retiring-span");
                    }
                    (
                        RecordKey::ServiceRestartStreak(object, 0),
                        Record::ServiceRestartStreak {
                            generation: 1,
                            count: 1,
                        },
                    ) if object.id == service => {
                        present.insert("service-restart-streak");
                    }
                    (RecordKey::PermanentUsage(_), Record::PermanentUsage(value))
                        if value.count == 4 =>
                    {
                        present.insert("quota");
                    }
                    (RecordKey::PermanentPermit(object, 0), Record::PermanentPermit(permit))
                        if object == active && permit.node == node =>
                    {
                        present.insert("permit");
                    }
                    (
                        RecordKey::Subject(Subject::Object(object)),
                        Record::Resource(Resource::Permanent(value)),
                    ) if object.id == active.id
                        && value
                            .observed
                            .first()
                            .is_some_and(|report| report.state == ReplicaState::Uncertain) =>
                    {
                        let label = if object == active {
                            "resource"
                        } else {
                            "live-index"
                        };
                        present.insert(label);
                    }
                    (
                        RecordKey::Subject(Subject::Object(object)),
                        Record::Resource(Resource::Permanent(value)),
                    ) if object.id == vm
                        && value
                            .observed
                            .first()
                            .is_some_and(|report| report.state == ReplicaState::Stopped) =>
                    {
                        present.insert("vm-observed");
                    }
                    (
                        RecordKey::Subject(Subject::Object(object)),
                        Record::Resource(Resource::Permanent(value)),
                    ) if object.id == service
                        && value.state == PermanentState::Deleting
                        && !value.observed.is_empty() =>
                    {
                        present.insert("service-deleting");
                    }
                    (RecordKey::Subject(Subject::Object(object)), Record::Tombstone)
                        if object == tombstone =>
                    {
                        present.insert("tombstone");
                    }
                    _ => {}
                }
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        present,
        [
            "quota",
            "permit",
            "resource",
            "live-index",
            "tombstone",
            "vm-observed",
            "service-deleting",
            "fence",
            "permit-sequence",
            "reservation-instance",
            "declarative-reservation",
            "reconcile-index",
            "run-index",
            "cleanup-run-index",
            "held-cleanup",
            "restart-gate",
            "accepted-sample-and-exit",
            "service-health",
            "service-retiring-span",
            "service-restart-streak"
        ]
        .into_iter()
        .collect()
    );
    let destination = tempfile::tempdir().unwrap();
    let receiver = crate::SqliteStore::create_empty_member(
        destination.path().join("receiver.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..source.marker()
        },
    )
    .await
    .unwrap();
    install(
        &receiver.database,
        image.meta.clone(),
        copy_snapshot(&mut image.snapshot),
    )
    .await
    .unwrap();
    let (command, expected) = replay.unwrap();
    let replayed = receiver
        .database
        .run(move |handle| {
            let transaction = handle
                .connection
                .unchecked_transaction()
                .map_err(sql_error)?;
            canaveral_domain::apply(&mut Rows::new(&transaction, None), command)
        })
        .await
        .unwrap();
    assert_eq!(replayed, expected);
    let mut restored = build(&receiver.database).await.unwrap();
    assert_same_snapshot(&mut image.snapshot, &mut restored.snapshot);
    receiver.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

#[tokio::test]
async fn volume_dispatch_and_ledger_survive_restart_and_snapshot() {
    use crate::tests::{
        assert_same_snapshot, bootstrap, command, copy_snapshot, create, operator,
        seed_ephemeral_queue,
    };
    use canaveral_domain::*;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("store.db");
    let mut store = create(&path).await;
    bootstrap(&store).await;
    let (node, project, _, _) = seed_ephemeral_queue(&store).await;
    let marker = store.marker();
    let actor = Actor::Node(node);
    let read = |kind| Query { actor, at: 0, kind };
    let View::Resource(Resource::Node(host)) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LocalNode {
                node_id: node.node_id,
            },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no host");
    };
    let inventory = NodeInventory {
        reported_at: host.inventory.reported_at + 1,
        disk: Some(DiskInventory {
            total_bytes: 8192,
            available_bytes: 8192,
        }),
        ..host.inventory
    };
    let Outcome::V1(Applied::Resource(Resource::Node(host))) = store
        .propose(command(
            actor,
            7_000,
            None,
            Mutation::ReportInventory {
                node_id: node.node_id,
                incarnation: node.incarnation,
                inventory,
            },
        ))
        .await
        .unwrap()
    else {
        panic!("inventory refused");
    };
    let mut roles = host.cluster.roles.clone();
    roles.host.insert(HostRole::Volume);
    let change = store
        .propose(command(
            operator(),
            7_001,
            Some(host.version),
            Mutation::ConfigureNode {
                node,
                roles: Some(roles),
                name: None,
                tenancy: None,
                budgets: Some(NodeBudgets {
                    volume_bytes: 8192,
                    ..host.cluster.budgets
                }),
            },
        ))
        .await
        .unwrap();
    assert!(
        matches!(change, Outcome::V1(Applied::Resource(_))),
        "{change:?}"
    );

    let object = volume_object(project, Uuid::from_u128(700));
    let copy_id = Uuid::from_u128(701);
    let View::CapacityLedger(ledger) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::CapacityLedger { node },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no ledger");
    };
    let steps = [
        command(
            operator(),
            7_002,
            None,
            Mutation::CreateVolume {
                object,
                spec: VolumeSpec {
                    size_bytes: 4096,
                    placement: VolumePlacement::Scheduled,
                },
            },
        ),
        command(
            actor,
            7_003,
            Some(1),
            Mutation::AllocateVolume {
                object,
                copy_id,
                node,
                expected_ledger: ledger.revision,
            },
        ),
        command(
            actor,
            7_004,
            None,
            Mutation::BeginVolumeOperation {
                object,
                copy_id,
                generation: 1,
                epoch: 1,
                operation: VolumeOperation::Provision,
            },
        ),
        command(
            actor,
            7_005,
            None,
            Mutation::ReportVolume {
                object,
                report: VolumeReport {
                    operation_id: 1,
                    copy_id,
                    generation: 1,
                    epoch: 1,
                    sequence: 1,
                    consumer: None,
                    event: VolumeEvent::Provisioned { size_bytes: 4096 },
                },
            },
        ),
        command(
            operator(),
            7_006,
            Some(3),
            Mutation::GrowVolume {
                object,
                size_bytes: 8192,
            },
        ),
        command(
            actor,
            7_007,
            None,
            Mutation::BeginVolumeOperation {
                object,
                copy_id,
                generation: 2,
                epoch: 1,
                operation: VolumeOperation::Grow,
            },
        ),
    ];
    for step in steps {
        let expected = store.propose(step.clone()).await.unwrap();
        assert!(
            !matches!(expected, Outcome::V1(Applied::Rejected(_))),
            "{expected:?}"
        );
        store.shutdown().await.unwrap();
        store = crate::SqliteStore::open(&path, marker).await.unwrap();
        assert_eq!(store.propose(step).await.unwrap(), expected);
    }
    let View::VolumeCopy {
        volume,
        copy: Some(copy),
    } = store
        .read(read(QueryKind::VolumeCopy { object }))
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no copy");
    };
    assert_eq!(volume.spec.size_bytes, 8192);
    assert_eq!(volume.conditions, [VolumeCondition::GrowthPending]);
    assert_eq!(copy.observed_bytes, Some(4096));
    let dispatch = copy.dispatch.unwrap();
    assert_eq!(dispatch.operation_id, 2);
    assert_eq!(dispatch.generation, 2);
    assert_eq!(dispatch.engine_generation, 1);
    assert_eq!(dispatch.size_bytes, Some(8192));
    assert_eq!(
        store
            .propose(command(
                operator(),
                7_012,
                None,
                Mutation::ClearVolumeHold {
                    object,
                    copy_id,
                    epoch: 1,
                }
            ))
            .await
            .unwrap(),
        Applied::Empty.into()
    );
    let volume_id = volume_engine_id(object);
    let query_floor = || read(QueryKind::VolumeEngineFloor { volume_id });
    let floor = VolumeEngineFloor {
        volume_id,
        copy_id,
        generation: 1,
        epoch: 1,
        deleted: false,
        attach_authorized: false,
        answered_epoch: Some(1),
    };
    assert_eq!(
        store.read(query_floor()).await.unwrap().unwrap().value,
        View::VolumeEngineFloor(Some(floor))
    );
    let mut image = build(&store.database).await.unwrap();
    let limits = crate::SnapshotLimits::default();
    let (header, bytes) = envelope(&mut image.snapshot, marker, limits).unwrap();
    let mut audit_found = false;
    visit(&header, &mut image.snapshot, bytes, limits.frame_bytes, |row| {
        if let Row::Record { key: RecordKey::VolumeRecoveryAudit { .. }, value } = row {
            assert!(matches!(value,
                Record::VolumeRecoveryAudit(audit) if audit.object == object && audit.copy_id == copy_id
                    && audit.node == node && audit.epoch == 1 && audit.action == VolumeRecoveryAction::ClearHold));
            audit_found = true;
        }
        Ok(())
    }).unwrap();
    assert!(audit_found);
    let destination = tempfile::tempdir().unwrap();
    let receiver = crate::SqliteStore::create_empty_member(
        destination.path().join("standby.db"),
        StoreMarker {
            node_id: Uuid::new_v4(),
            ..marker
        },
    )
    .await
    .unwrap();
    install(
        &receiver.database,
        image.meta.clone(),
        copy_snapshot(&mut image.snapshot),
    )
    .await
    .unwrap();
    let mut restored = build(&receiver.database).await.unwrap();
    assert_same_snapshot(&mut image.snapshot, &mut restored.snapshot);
    receiver.shutdown().await.unwrap();

    let grown = store
        .propose(command(
            actor,
            7_008,
            None,
            Mutation::ReportVolume {
                object,
                report: VolumeReport {
                    operation_id: 2,
                    copy_id,
                    generation: 2,
                    epoch: 1,
                    sequence: 2,
                    consumer: None,
                    event: VolumeEvent::Grown { size_bytes: 8192 },
                },
            },
        ))
        .await
        .unwrap();
    let Outcome::V1(Applied::Resource(Resource::Volume(volume))) = grown else {
        panic!("{grown:?}")
    };
    assert_eq!(volume.observed.unwrap().size_bytes, Some(8192));
    let deleting = store
        .propose(command(
            operator(),
            7_009,
            Some(volume.version),
            Mutation::DeleteVolume { object },
        ))
        .await
        .unwrap();
    let Outcome::V1(Applied::Resource(Resource::Volume(volume))) = deleting else {
        panic!("{deleting:?}");
    };
    assert_eq!(volume.state, VolumeState::Deleting);
    assert_eq!(volume.conditions, [VolumeCondition::DeletionPending]);
    assert!(matches!(
        store
            .propose(command(
                actor,
                7_010,
                None,
                Mutation::BeginVolumeOperation {
                    object,
                    copy_id,
                    generation: 2,
                    epoch: 1,
                    operation: VolumeOperation::Delete,
                }
            ))
            .await
            .unwrap(),
        Outcome::V1(Applied::VolumeDispatch(_))
    ));
    let report = |event, operation_id, sequence| Mutation::ReportVolume {
        object,
        report: VolumeReport {
            operation_id,
            copy_id,
            generation: 2,
            epoch: 1,
            sequence,
            consumer: None,
            event,
        },
    };
    let refusal = VolumeEvent::Refused {
        reason: VolumeRefusal::OwnershipMismatch,
    };
    assert!(matches!(
        store
            .propose(command(actor, 7_011, None, report(refusal, 3, 3)))
            .await
            .unwrap(),
        Outcome::V1(Applied::Resource(Resource::Volume(_)))
    ));
    store.shutdown().await.unwrap();
    store = crate::SqliteStore::open(&path, marker).await.unwrap();
    assert!(matches!(
        store.read(read(QueryKind::VolumeCopy { object })).await.unwrap().unwrap().value,
        View::VolumeCopy { copy: Some(copy), .. }
            if copy.refusal == Some(VolumeRefusal::OwnershipMismatch) && copy.dispatch.is_none()
    ));
    let retry = store
        .propose(command(
            actor,
            7_013,
            None,
            Mutation::BeginVolumeOperation {
                object,
                copy_id,
                generation: 2,
                epoch: 1,
                operation: VolumeOperation::Delete,
            },
        ))
        .await
        .unwrap();
    assert!(
        matches!(retry, Outcome::V1(Applied::VolumeDispatch(dispatch)) if dispatch.operation_id == 4)
    );
    assert_eq!(
        store
            .propose(command(
                actor,
                7_014,
                None,
                report(VolumeEvent::Deleted, 4, 4)
            ))
            .await
            .unwrap(),
        Applied::Empty.into()
    );
    let View::CapacityLedger(ledger) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::CapacityLedger { node },
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("no ledger");
    };
    assert!(ledger.volume_copies.is_empty());
    store.shutdown().await.unwrap();
    store = crate::SqliteStore::open(&path, marker).await.unwrap();
    assert_eq!(
        store.read(query_floor()).await.unwrap().unwrap().value,
        View::VolumeEngineFloor(Some(VolumeEngineFloor {
            deleted: true,
            ..floor
        }))
    );
    assert_eq!(
        store
            .read(Query {
                actor: operator(),
                at: 0,
                kind: QueryKind::Get(Subject::Object(object))
            })
            .await
            .unwrap(),
        Err(ErrorCode::NotFound)
    );
    store.shutdown().await.unwrap();
}

#[cfg(test)]
pub(crate) fn rewrite_test_header(
    image: &mut SnapshotFile,
    marker: crate::StoreMarker,
    edit: impl FnOnce(&mut serde_json::Value),
) -> File {
    let limits = crate::SnapshotLimits::default();
    let (header, bytes) = envelope(image, marker, limits).unwrap();
    let mut modified = serde_json::to_value(&header).unwrap();
    edit(&mut modified);
    let mut out = tempfile::tempfile().unwrap();
    out.write_all(MAGIC).unwrap();
    write_frame(&mut out, &[&encode(&modified).unwrap()]).unwrap();
    visit(&header, image, bytes, limits.frame_bytes, |row| {
        write_frame(&mut out, &[&encode(&row).unwrap()])
    })
    .unwrap();
    finish(&mut out, || Ok(())).unwrap();
    out
}
