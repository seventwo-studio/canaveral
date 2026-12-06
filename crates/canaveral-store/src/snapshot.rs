use crate::{
    database::{decode, encode, raft_state, save_raft_state, sql_error, sql_index, Database},
    raft::{io_error, last_applied, Types, APPLIED, MEMBERSHIP},
    records::Rows,
    StoreMarker,
};
use canaveral_domain::{
    ChangeRecord, Record, RecordKey, Resource, Subject, Transaction, PHASE_ZERO_CHANGE_RETENTION,
};
use openraft::type_config::alias::{SnapshotMetaOf, SnapshotOf};
use rusqlite::{params, Connection};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
};
use uuid::Uuid;

const MAGIC: &[u8; 8] = b"CNVSNP01";
const FOOTER: u64 = 16;
const CHUNK: usize = 64 * 1024;
const MAX_FRAME: usize = 32 * 1024 * 1024;
pub(crate) const MAX_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const SNAPSHOT_META: &str = "snapshot_meta";
pub(crate) type Meta = SnapshotMetaOf<Types>;
pub(crate) type Snapshot = SnapshotOf<Types, File>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Header {
    installation: Uuid,
    epoch: u64,
    pub(crate) meta: Meta,
    floor: u64,
    latest: u64,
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

fn write_frame(out: &mut impl Write, budget: &mut u64, value: &impl Serialize) -> io::Result<()> {
    let bytes = encode(value).map_err(io_error)?;
    if bytes.len() > MAX_FRAME {
        return Err(invalid("snapshot frame exceeds limit"));
    }
    *budget = budget
        .checked_sub(bytes.len() as u64 + 4)
        .ok_or_else(|| invalid("snapshot exceeds size limit"))?;
    out.write_all(&(bytes.len() as u32).to_be_bytes())?;
    for chunk in bytes.chunks(CHUNK) {
        out.write_all(chunk)?;
    }
    Ok(())
}

fn read_frame<T: DeserializeOwned>(input: &mut io::Take<BufReader<&mut File>>) -> io::Result<T> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size);
    if size == 0 || size as usize > MAX_FRAME || u64::from(size) > input.limit() {
        return Err(invalid("invalid snapshot frame length"));
    }
    let mut bytes = vec![0; size as usize];
    for chunk in bytes.chunks_mut(CHUNK) {
        input.read_exact(chunk)?;
    }
    decode(&bytes).map_err(io_error)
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

fn checksum(file: &mut File, size: u64) -> io::Result<u64> {
    file.rewind()?;
    let mut crc = 0;
    let mut remaining = size;
    let mut chunk = [0; CHUNK];
    while remaining > 0 {
        let count = remaining.min(CHUNK as u64) as usize;
        file.read_exact(&mut chunk[..count])?;
        for byte in &chunk[..count] {
            crc = (crc << 8) ^ CRC_TABLE[((crc >> 56) as u8 ^ byte) as usize];
        }
        remaining -= count as u64;
    }
    Ok(crc)
}

fn scan_header(input: &mut io::Take<BufReader<&mut File>>) -> io::Result<Header> {
    let mut magic = [0; MAGIC.len()];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("unsupported snapshot format"));
    }
    read_frame(input)
}

pub(crate) fn validate(file: &mut File, identity: StoreMarker) -> io::Result<(Header, u64)> {
    let size = file.metadata()?.len();
    if !(MAGIC.len() as u64 + FOOTER..=MAX_BYTES).contains(&size) {
        return Err(invalid("invalid snapshot size"));
    }
    let body = size - FOOTER;
    let mut footer = [0; FOOTER as usize];
    file.seek(SeekFrom::Start(body))?;
    file.read_exact(&mut footer)?;
    if footer[..8] != size.to_be_bytes() || footer[8..] != checksum(file, body)?.to_be_bytes() {
        return Err(invalid("snapshot length or checksum mismatch"));
    }
    file.rewind()?;
    let header = scan_header(&mut BufReader::new(file).take(body))?;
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
    Ok((header, body))
}

pub(crate) async fn build(db: &Database) -> io::Result<Snapshot> {
    let identity = db.marker();
    #[cfg(test)]
    let fault = db
        .run(|handle| Ok(handle.fault.clone()))
        .await
        .map_err(io_error)?;
    let mut snapshot = db
        .snapshot_io(move |reader, directory| {
            let tx = reader.transaction().map_err(sql)?;
            let last = last_applied(&tx).map_err(io_error)?;
            let membership = raft_state(&tx, MEMBERSHIP).map_err(io_error)?;
            let (floor, latest): (i64, i64) = tx
                .query_row(
                    "SELECT floor, latest FROM change_bounds WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(sql)?;
            let header = Header {
                installation: identity.installation_id,
                epoch: identity.epoch,
                meta: Meta {
                    last_log_id: last,
                    last_membership: membership
                        .ok_or_else(|| invalid("snapshot requires an applied membership"))?,
                },
                floor: u64::try_from(floor).map_err(|_| invalid("invalid change floor"))?,
                latest: u64::try_from(latest).map_err(|_| invalid("invalid change cursor"))?,
            };
            let mut file = tempfile::tempfile_in(directory)?;
            {
                let mut out = BufWriter::with_capacity(CHUNK, &mut file);
                out.write_all(MAGIC)?;
                let mut budget = MAX_BYTES - FOOTER - MAGIC.len() as u64;
                write_frame(&mut out, &mut budget, &header)?;
                let mut statement = tx
                    .prepare("SELECT key, data FROM records ORDER BY key")
                    .map_err(sql)?;
                let mut rows = statement.query([]).map_err(sql)?;
                while let Some(row) = rows.next().map_err(sql)? {
                    write_frame(
                        &mut out,
                        &mut budget,
                        &Row::Record {
                            key: decode(
                                row.get_ref(0)
                                    .map_err(sql)?
                                    .as_blob()
                                    .map_err(|_| invalid("invalid record key"))?,
                            )
                            .map_err(io_error)?,
                            value: decode(
                                row.get_ref(1)
                                    .map_err(sql)?
                                    .as_blob()
                                    .map_err(|_| invalid("invalid record value"))?,
                            )
                            .map_err(io_error)?,
                        },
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
                    write_frame(
                        &mut out,
                        &mut budget,
                        &Row::Change {
                            value: decode(
                                row.get_ref(0)
                                    .map_err(sql)?
                                    .as_blob()
                                    .map_err(|_| invalid("invalid change row"))?,
                            )
                            .map_err(io_error)?,
                        },
                    )?;
                }
                out.flush()?;
            }
            let body = file.metadata()?.len();
            let size = body
                .checked_add(FOOTER)
                .filter(|size| *size <= MAX_BYTES)
                .ok_or_else(|| invalid("snapshot exceeds size limit"))?;
            let crc = checksum(&mut file, body)?;
            file.write_all(&size.to_be_bytes())?;
            file.write_all(&crc.to_be_bytes())?;
            Ok(Snapshot {
                meta: header.meta,
                snapshot: file,
            })
        })
        .await?;
    validate(&mut snapshot.snapshot, identity)?;
    db.run(move |handle| {
        Ok((|| {
            let tx = handle.connection.transaction().map_err(sql)?;
            let current: Option<Meta> = raft_state(&tx, SNAPSHOT_META).map_err(io_error)?;
            if current
                .as_ref()
                .is_none_or(|current| current.last_log_id < snapshot.meta.last_log_id)
            {
                publish(&tx, &mut snapshot.snapshot, &snapshot.meta)?;
                #[cfg(test)]
                if let Some(fault) = &handle.fault {
                    fault.snapshot(crate::tests::Point::SnapshotPublish)?;
                }
            }
            tx.commit().map_err(sql)?;
            snapshot.snapshot.rewind()?;
            Ok(snapshot)
        })())
    })
    .await
    .map_err(io_error)?
}

fn publish(tx: &Connection, file: &mut File, meta: &Meta) -> io::Result<()> {
    file.rewind()?;
    tx.execute("DELETE FROM snapshot_chunks", []).map_err(sql)?;
    let mut statement = tx
        .prepare("INSERT INTO snapshot_chunks VALUES (?1, ?2)")
        .map_err(sql)?;
    let mut input = BufReader::with_capacity(CHUNK, file);
    let mut bytes = [0; CHUNK];
    let mut position = 0;
    loop {
        let count = input.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        statement
            .execute(params![position, &bytes[..count]])
            .map_err(sql)?;
        position += 1;
    }
    save_raft_state(tx, SNAPSHOT_META, meta).map_err(io_error)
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
            if data.len() > CHUNK || size > MAX_BYTES {
                return Err(invalid("invalid stored snapshot size"));
            }
            file.write_all(data)?;
        }
        let (header, _) = validate(&mut file, identity)?;
        if header.meta != meta {
            return Err(invalid("stored snapshot metadata mismatch"));
        }
        file.rewind()?;
        Ok(Some(Snapshot {
            meta,
            snapshot: file,
        }))
    })
    .await
}

pub(crate) async fn install(db: &Database, meta: Meta, mut file: File) -> io::Result<()> {
    let identity = db.marker();
    // Receive targets must be private and handed over with no live writers.
    let (mut file, header, body) = tokio::task::spawn_blocking(move || {
        let (header, body) = validate(&mut file, identity)?;
        if header.meta != meta {
            return Err(invalid("snapshot metadata mismatch"));
        }
        Ok((file, header, body))
    })
    .await
    .map_err(|_| io::Error::other("snapshot validation stopped"))??;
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
                #[cfg(test)]
                handle.fault.as_ref(),
            )?;
            save_raft_state(&tx, APPLIED, &header.meta.last_log_id.unwrap()).map_err(io_error)?;
            save_raft_state(&tx, MEMBERSHIP, &header.meta.last_membership).map_err(io_error)?;
            tx.execute(
                "UPDATE change_bounds SET floor = ?1, latest = ?2 WHERE singleton = 1",
                params![
                    sql_index(header.floor).map_err(io_error)?,
                    sql_index(header.latest).map_err(io_error)?
                ],
            )
            .map_err(sql)?;
            publish(&tx, &mut file, &header.meta)?;
            #[cfg(test)]
            if let Some(fault) = &handle.fault {
                fault.snapshot(crate::tests::Point::SnapshotPublish)?;
            }
            tx.commit().map_err(sql)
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
    #[cfg(test)] fault: Option<&crate::tests::Fault>,
) -> io::Result<()> {
    file.rewind()?;
    let mut input = BufReader::with_capacity(CHUNK, file).take(body);
    scan_header(&mut input)?;
    let mut records = Rows::new(
        tx,
        #[cfg(test)]
        None,
    );
    let mut previous_key = Vec::new();
    let mut cursor = header.floor;
    let mut changes = false;
    let mut insert_change = tx
        .prepare("INSERT INTO changes VALUES (?1, ?2)")
        .map_err(sql)?;
    while input.limit() != 0 {
        match read_frame::<Row>(&mut input)? {
            Row::Record { key, value } => {
                let encoded = encode(&key).map_err(io_error)?;
                if changes || encoded <= previous_key || value == Record::Pruned {
                    return Err(invalid("invalid record ordering or type in snapshot"));
                }
                if key == RecordKey::Subject(Subject::Installation)
                    && !matches!(&value, Record::Resource(Resource::Installation(installation)) if installation.id == header.installation)
                {
                    return Err(invalid("snapshot installation row does not match header"));
                }
                previous_key = encoded;
                records.put(key, value).map_err(io_error)?;
            }
            Row::Change { value } => {
                changes = true;
                cursor += 1;
                if value.cursor.0 != cursor || cursor > header.latest {
                    return Err(invalid("invalid change ordering in snapshot"));
                }
                insert_change
                    .execute(params![
                        sql_index(cursor).map_err(io_error)?,
                        encode(&value).map_err(io_error)?
                    ])
                    .map_err(sql)?;
            }
        }
        #[cfg(test)]
        if let Some(fault) = fault {
            fault.snapshot(crate::tests::Point::SnapshotInstall)?;
        }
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
    let crc = checksum(&mut image, body.len() as u64).unwrap();
    image
        .write_all(&(body.len() as u64 + FOOTER).to_be_bytes())
        .unwrap();
    image.write_all(&crc.to_be_bytes()).unwrap();
    let error = validate(&mut image, identity).err().unwrap();
    assert_eq!(error.to_string(), "unsupported snapshot format");

    image.rewind().unwrap();
    image.write_all(b"123456789").unwrap();
    assert_eq!(checksum(&mut image, 9).unwrap(), 0x6C40_DF5F_0B49_7347);
}
