use super::ScyllaDescriptor;
use crate::collab_txs::{
    DeleteSnapshot, PurgeCollabData, ReadAllSnapshots, ReadLatestSnapshot, ReadOpsAfter, WriteOp,
    WriteOpsBatch, WriteSnapshot,
};
use chrono::{DateTime, Utc};
use dal_tx_impl::impl_transaction;
use kernel::{CollabOp, CollabSnapshot, NewCollabOp, NewCollabSnapshot};
use scylla::batch::{Batch, BatchType};
use scylla::frame::value::CqlTimestamp;
use scylla::prepared_statement::PreparedStatement;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use utils::errors::{NanoServiceError, NanoServiceErrorStatus};
use uuid::Uuid;

type PreparedCache = RwLock<HashMap<(usize, String, &'static str), PreparedStatement>>;

fn prepared_cache() -> &'static PreparedCache {
    static CACHE: OnceLock<PreparedCache> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

async fn get_prepared(
    dal: &ScyllaDescriptor,
    name: &'static str,
    build_cql: impl FnOnce(&str) -> String,
) -> Result<PreparedStatement, NanoServiceError> {
    let session_id = Arc::as_ptr(&dal.session) as usize;
    let key = (session_id, dal.keyspace.clone(), name);
    if let Some(stmt) = prepared_cache()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return Ok(stmt);
    }

    let cql = build_cql(&dal.keyspace);
    let stmt = dal
        .session
        .prepare(cql)
        .await
        .map_err(|e| scylla_err("Failed to prepare statement", e))?;
    prepared_cache()
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, stmt.clone());
    Ok(stmt)
}

fn scylla_err(msg: &str, e: impl std::fmt::Display) -> NanoServiceError {
    NanoServiceError::new(
        format!("{}: {}", msg, e),
        NanoServiceErrorStatus::InternalServerError,
    )
}

#[impl_transaction(ScyllaDescriptor, WriteOp, write_op)]
async fn write_op(&self, new_op: NewCollabOp) -> Result<(), NanoServiceError> {
    let created_at = CqlTimestamp(new_op.created_at.timestamp_millis());
    let stmt = get_prepared(self, "write_op", |ks| {
        format!(
            "INSERT INTO {ks}.ops_v2 (doc_id, sequence, op_id, client_id, data, created_at) VALUES (?, ?, ?, ?, ?, ?)"
        )
    })
    .await?;
    self.session
        .execute_unpaged(
            &stmt,
            (
                new_op.doc_id,
                new_op.sequence,
                new_op.op_id,
                new_op.client_id,
                new_op.data.as_slice(),
                created_at,
            ),
        )
        .await
        .map_err(|e| scylla_err("Failed to write op", e))?;
    Ok(())
}

impl WriteOpsBatch for ScyllaDescriptor {
    async fn write_ops_batch(&self, ops: Vec<NewCollabOp>) -> Result<(), NanoServiceError> {
        if ops.is_empty() {
            return Ok(());
        }
        if ops.len() == 1 {
            if let Some(op) = ops.into_iter().next() {
                return self.write_op(op).await;
            }
            return Ok(());
        }

        let stmt = get_prepared(self, "write_op", |ks| {
            format!(
                "INSERT INTO {ks}.ops_v2 (doc_id, sequence, op_id, client_id, data, created_at) VALUES (?, ?, ?, ?, ?, ?)"
            )
        })
        .await?;

        let mut batch = Batch::new(BatchType::Unlogged);
        let mut values = Vec::with_capacity(ops.len());
        for op in ops {
            batch.append_statement(stmt.clone());
            values.push((
                op.doc_id,
                op.sequence,
                op.op_id,
                op.client_id,
                op.data,
                CqlTimestamp(op.created_at.timestamp_millis()),
            ));
        }

        self.session
            .batch(&batch, values)
            .await
            .map_err(|e| scylla_err("Failed to write op batch", e))?;
        Ok(())
    }
}

#[impl_transaction(ScyllaDescriptor, ReadOpsAfter, read_ops_after)]
async fn read_ops_after(
    &self,
    doc_id: Uuid,
    sequence: i64,
) -> Result<Vec<CollabOp>, NanoServiceError> {
    let stmt = get_prepared(self, "read_ops_after", |ks| {
        format!(
            "SELECT doc_id, sequence, op_id, client_id, data, created_at FROM {ks}.ops_v2 WHERE doc_id = ? AND sequence > ?"
        )
    })
    .await?;
    let result = self
        .session
        .execute_unpaged(&stmt, (doc_id, sequence))
        .await
        .map_err(|e| scylla_err("Failed to read ops", e))?;

    let rows = result
        .into_rows_result()
        .map_err(|e| scylla_err("Failed to parse rows", e))?;
    let mut ops = Vec::new();
    for row in rows
        .rows::<(Uuid, i64, Uuid, Uuid, Vec<u8>, CqlTimestamp)>()
        .map_err(|e| scylla_err("Failed to deserialize ops", e))?
    {
        let (doc_id, sequence, op_id, client_id, data, created_at) =
            row.map_err(|e| scylla_err("Failed to read op row", e))?;
        let created_at = DateTime::from_timestamp_millis(created_at.0).unwrap_or_else(Utc::now);
        ops.push(CollabOp {
            doc_id,
            sequence,
            created_at,
            op_id,
            client_id,
            data,
        });
    }
    Ok(ops)
}

#[impl_transaction(ScyllaDescriptor, WriteSnapshot, write_snapshot)]
async fn write_snapshot(&self, new_snapshot: NewCollabSnapshot) -> Result<(), NanoServiceError> {
    let taken_at = CqlTimestamp(new_snapshot.taken_at.timestamp_millis());
    let stmt = get_prepared(self, "write_snapshot", |ks| {
        format!(
            "INSERT INTO {ks}.snapshots_v2 (doc_id, generation, through_sequence, data, checksum, taken_at) VALUES (?, ?, ?, ?, ?, ?)"
        )
    })
    .await?;
    self.session
        .execute_unpaged(
            &stmt,
            (
                new_snapshot.doc_id,
                new_snapshot.generation,
                new_snapshot.through_sequence,
                new_snapshot.data.as_slice(),
                &new_snapshot.checksum,
                taken_at,
            ),
        )
        .await
        .map_err(|e| scylla_err("Failed to write snapshot", e))?;
    Ok(())
}

#[impl_transaction(ScyllaDescriptor, ReadLatestSnapshot, read_latest_snapshot)]
async fn read_latest_snapshot(
    &self,
    doc_id: Uuid,
) -> Result<Option<CollabSnapshot>, NanoServiceError> {
    let stmt = get_prepared(self, "read_latest_snapshot", |ks| {
        format!(
            "SELECT doc_id, generation, through_sequence, data, checksum, taken_at FROM {ks}.snapshots_v2 WHERE doc_id = ? ORDER BY generation DESC LIMIT 1"
        )
    })
    .await?;
    let result = self
        .session
        .execute_unpaged(&stmt, (doc_id,))
        .await
        .map_err(|e| scylla_err("Failed to read snapshot", e))?;

    let rows = result
        .into_rows_result()
        .map_err(|e| scylla_err("Failed to parse rows", e))?;
    let mut iter = rows
        .rows::<(Uuid, i64, i64, Vec<u8>, String, CqlTimestamp)>()
        .map_err(|e| scylla_err("Failed to deserialize snapshot", e))?;
    if let Some(row) = iter.next() {
        let (doc_id, generation, through_sequence, data, checksum, taken_at) =
            row.map_err(|e| scylla_err("Failed to read snapshot row", e))?;
        let taken_at = DateTime::from_timestamp_millis(taken_at.0).unwrap_or_else(Utc::now);
        return Ok(Some(CollabSnapshot {
            doc_id,
            generation,
            through_sequence,
            data,
            checksum,
            taken_at,
        }));
    }
    Ok(None)
}

#[impl_transaction(ScyllaDescriptor, ReadAllSnapshots, read_all_snapshots)]
async fn read_all_snapshots(&self, doc_id: Uuid) -> Result<Vec<CollabSnapshot>, NanoServiceError> {
    let result = self
        .session
        .query_unpaged(
            format!(
                "SELECT doc_id, generation, through_sequence, data, checksum, taken_at FROM {}.snapshots_v2 WHERE doc_id = ?",
                self.keyspace
            ),
            (doc_id,),
        )
        .await
        .map_err(|e| scylla_err("Failed to read snapshots", e))?;

    let rows = result
        .into_rows_result()
        .map_err(|e| scylla_err("Failed to parse rows", e))?;
    let mut snapshots = Vec::new();
    for row in rows
        .rows::<(Uuid, i64, i64, Vec<u8>, String, CqlTimestamp)>()
        .map_err(|e| scylla_err("Failed to deserialize snapshots", e))?
    {
        let (doc_id, generation, through_sequence, data, checksum, taken_at) =
            row.map_err(|e| scylla_err("Failed to read snapshot row", e))?;
        let taken_at = DateTime::from_timestamp_millis(taken_at.0).unwrap_or_else(Utc::now);
        snapshots.push(CollabSnapshot {
            doc_id,
            generation,
            through_sequence,
            data,
            checksum,
            taken_at,
        });
    }
    Ok(snapshots)
}

#[impl_transaction(ScyllaDescriptor, DeleteSnapshot, delete_snapshot)]
async fn delete_snapshot(&self, doc_id: Uuid, generation: i64) -> Result<(), NanoServiceError> {
    let stmt = get_prepared(self, "delete_snapshot", |ks| {
        format!("DELETE FROM {ks}.snapshots_v2 WHERE doc_id = ? AND generation = ?")
    })
    .await?;
    self.session
        .execute_unpaged(&stmt, (doc_id, generation))
        .await
        .map_err(|e| scylla_err("Failed to delete snapshot", e))?;
    Ok(())
}

/// Erase every collaboration row for a document. Covers both the ordered
/// tables in active use and the legacy tables so right-to-erasure cannot be
/// defeated by data landing in either schema generation.
#[impl_transaction(ScyllaDescriptor, PurgeCollabData, purge_collab_data)]
async fn purge_collab_data(&self, doc_id: Uuid) -> Result<(), NanoServiceError> {
    for table in ["ops_v2", "snapshots_v2", "ops", "snapshots"] {
        self.session
            .query_unpaged(
                format!("DELETE FROM {}.{} WHERE doc_id = ?", self.keyspace, table),
                (doc_id,),
            )
            .await
            .map_err(|e| scylla_err("Failed to purge collab data", e))?;
    }
    Ok(())
}
