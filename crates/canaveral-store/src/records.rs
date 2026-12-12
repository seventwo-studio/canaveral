use crate::database::{decode, encode, sql_error, sql_index};
use canaveral_domain::{
    Change, ChangeRecord, Collection, Cursor, Node, Object, Reader, Record, RecordKey, Resource,
    StorageResult, StoreError, Subject, Transaction, PHASE_ZERO_CHANGE_RETENTION,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) struct Rows<'db> {
    connection: &'db Connection,
    node_writes: Option<BTreeMap<Uuid, Option<Node>>>,
    #[cfg(test)]
    fault: Option<&'db crate::tests::Fault>,
}

impl<'db> Rows<'db> {
    pub(crate) fn new(
        connection: &'db Connection,
        #[cfg(test)] fault: Option<&'db crate::tests::Fault>,
    ) -> Self {
        Self {
            connection,
            node_writes: None,
            #[cfg(test)]
            fault,
        }
    }

    pub(crate) fn track_node_writes(&mut self) {
        self.node_writes = Some(BTreeMap::new());
    }

    pub(crate) fn node_writes(&self) -> Option<&BTreeMap<Uuid, Option<Node>>> {
        self.node_writes
            .as_ref()
            .filter(|writes| !writes.is_empty())
    }

    pub(crate) fn node(&self, id: Uuid) -> StorageResult<Option<Node>> {
        match self.get(&RecordKey::Subject(Subject::Object(Object {
            collection: Collection::Nodes,
            id,
        })))? {
            Some(Record::Resource(Resource::Node(node))) => Ok(Some(node)),
            Some(Record::Tombstone) | None => Ok(None),
            _ => Err(StoreError::Corrupt),
        }
    }
}

impl Rows<'_> {
    pub(crate) fn control_state(&self) -> StorageResult<crate::replication::ControlState> {
        crate::replication::control_state(self.connection)
    }
    pub(crate) fn applied_membership(
        &self,
    ) -> StorageResult<Option<(crate::raft::LogId, crate::raft::Membership)>> {
        let Some(applied) = crate::raft::last_applied(self.connection)? else {
            return Ok(None);
        };
        let membership = crate::database::raft_state(self.connection, crate::raft::MEMBERSHIP)?
            .ok_or(StoreError::Corrupt)?;
        Ok(Some((applied, membership)))
    }
}

impl Reader for Rows<'_> {
    fn get(&self, key: &RecordKey) -> StorageResult<Option<Record>> {
        self.connection
            .query_row(
                "SELECT data FROM records WHERE key = ?1",
                [encode(key)?],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(sql_error)?
            .map(|data| decode(&data))
            .transpose()
    }

    fn objects(
        &self,
        collection: Collection,
        after: Option<Uuid>,
        limit: usize,
    ) -> StorageResult<Vec<(Object, Record)>> {
        // Use the empty blob as the lower bound for the first page. It sorts
        // before every valid UUID, including nil.
        let after = after
            .as_ref()
            .map_or(&[][..], |id| id.as_bytes().as_slice());
        let mut statement = self
            .connection
            .prepare(
                "SELECT object_id, data FROM records WHERE collection = ?1 AND object_id > ?2
             ORDER BY object_id LIMIT ?3",
            )
            .map_err(sql_error)?;
        let mut rows = statement
            .query(params![
                encode(&collection)?,
                after,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ])
            .map_err(sql_error)?;
        let mut objects = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            let id = Uuid::from_slice(
                row.get_ref(0)
                    .map_err(sql_error)?
                    .as_blob()
                    .map_err(|_| StoreError::Corrupt)?,
            )
            .map_err(|_| StoreError::Corrupt)?;
            let record = decode(&row.get::<_, Vec<u8>>(1).map_err(sql_error)?)?;
            objects.push((Object { collection, id }, record));
        }
        Ok(objects)
    }

    fn next_object_id(
        &self,
        collection: Collection,
        after: Option<Uuid>,
    ) -> StorageResult<Option<Uuid>> {
        let lower_bound = after
            .as_ref()
            .map_or(&[][..], |id| id.as_bytes().as_slice());
        self.connection
            .query_row(
                "SELECT object_id FROM records WHERE collection = ?1 AND object_id > ?2
                 ORDER BY object_id LIMIT 1",
                params![encode(&collection)?, lower_bound],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(sql_error)?
            .map(|bytes| Uuid::from_slice(&bytes).map_err(|_| StoreError::Corrupt))
            .transpose()
    }

    fn change_bounds(&self) -> StorageResult<(Cursor, Cursor)> {
        self.connection
            .query_row(
                "SELECT floor, latest FROM change_bounds WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(sql_error)
            .and_then(|(floor, latest)| Ok((Cursor(unsigned(floor)?), Cursor(unsigned(latest)?))))
    }

    fn change_rows(&self, after: Cursor, limit: usize) -> StorageResult<Vec<ChangeRecord>> {
        let mut statement = self
            .connection
            .prepare("SELECT data FROM changes WHERE cursor > ?1 ORDER BY cursor LIMIT ?2")
            .map_err(sql_error)?;
        let mut rows = statement
            .query(params![
                sql_index(after.0)?,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ])
            .map_err(sql_error)?;
        let mut changes = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            changes.push(decode(&row.get::<_, Vec<u8>>(0).map_err(sql_error)?)?);
        }
        Ok(changes)
    }
}

impl Transaction for Rows<'_> {
    fn put(&mut self, key: RecordKey, record: Record) -> StorageResult<()> {
        if let RecordKey::Subject(Subject::Object(Object {
            collection: Collection::Nodes,
            id,
        })) = &key
        {
            if self
                .node_writes
                .as_ref()
                .is_some_and(|writes| !writes.contains_key(id))
            {
                let before = self.node(*id)?;
                self.node_writes
                    .as_mut()
                    .expect("tracking node writes")
                    .insert(*id, before);
            }
        }
        let encoded_key = encode(&key)?;
        if record == Record::Pruned {
            self.connection
                .execute("DELETE FROM records WHERE key = ?1", [encoded_key])
                .map_err(sql_error)?;
            return Ok(());
        }
        let (collection, object_id) = match &key {
            RecordKey::Subject(Subject::Object(object)) => (
                Some(encode(&object.collection)?),
                Some(object.id.as_bytes().as_slice()),
            ),
            _ => (None, None),
        };
        self.connection
            .execute(
                "INSERT INTO records (key, data, collection, object_id) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (key) DO UPDATE SET data = excluded.data",
                params![encoded_key, encode(&record)?, collection, object_id],
            )
            .map_err(sql_error)?;
        #[cfg(test)]
        if let Some(fault) = self.fault {
            fault.reach(crate::tests::Point::MidApply);
        }
        Ok(())
    }

    fn append_change(&mut self, subject: Subject, change: Change) -> StorageResult<()> {
        let (previous_floor, latest) = self.change_bounds()?;
        let cursor = Cursor(latest.0.checked_add(1).ok_or(StoreError::Corrupt)?);
        let floor = cursor.0.saturating_sub(PHASE_ZERO_CHANGE_RETENTION as u64);
        let data = encode(&ChangeRecord {
            cursor,
            subject,
            change,
        })?;
        self.connection
            .execute(
                "INSERT INTO changes (cursor, data) VALUES (?1, ?2)",
                params![sql_index(cursor.0)?, data],
            )
            .map_err(sql_error)?;
        if floor > previous_floor.0 {
            self.connection
                .execute(
                    "DELETE FROM changes WHERE cursor <= ?1",
                    [sql_index(floor)?],
                )
                .map_err(sql_error)?;
        }
        self.connection
            .execute(
                "UPDATE change_bounds SET floor = ?1, latest = ?2 WHERE singleton = 1",
                params![sql_index(floor)?, sql_index(cursor.0)?],
            )
            .map_err(sql_error)?;
        Ok(())
    }
}

fn unsigned(value: i64) -> StorageResult<u64> {
    u64::try_from(value).map_err(|_| StoreError::Corrupt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_cursor_reads_keys_without_decoding_a_failed_record() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute(
                "CREATE TABLE records (collection BLOB, object_id BLOB, data BLOB)",
                [],
            )
            .unwrap();
        let collection = Collection::PermanentReconcile;
        let id = Uuid::from_u128(1);
        connection
            .execute(
                "INSERT INTO records VALUES (?1, ?2, ?3)",
                params![
                    encode(&collection).unwrap(),
                    id.as_bytes(),
                    &b"invalid record"[..]
                ],
            )
            .unwrap();
        let rows = Rows::new(&connection, None);
        assert!(matches!(
            rows.objects(collection, None, 1),
            Err(StoreError::Corrupt)
        ));
        assert_eq!(rows.next_object_id(collection, None).unwrap(), Some(id));
        assert_eq!(rows.next_object_id(collection, Some(id)).unwrap(), None);
    }
}
