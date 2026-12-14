use chrono::Utc;
use dal::{ProjectDocumentContent, WriteOp, WriteOpsBatch};
use kernel::NewCollabOp;
use tokio::sync::oneshot;
use utils::errors::{NanoServiceError, NanoServiceErrorStatus};
use uuid::Uuid;
use yrs::{Doc, GetString, ReadTxn, StateVector, Transact, Update, updates::decoder::Decode};

use crate::{
    room::{DocRoom, ESTIMATE_UNKNOWN, MAX_DOC_BYTES, PendingWalOp},
    sync_protocol::apply_update_safe,
};

const MAX_WAL_BATCH_OPS: usize = 64;
const MAX_WAL_BATCH_BYTES: usize = 256 * 1024;

const SIZE_ESTIMATE_HEADROOM: usize = 64;

pub struct AcceptedUpdate {
    pub sequence: i64,
    pub data: Vec<u8>,
}

fn projected_document_size(room: &DocRoom, update_bytes: &[u8]) -> Option<usize> {
    let current_state = {
        let doc = room.doc.read().ok()?;
        doc.transact()
            .encode_state_as_update_v1(&StateVector::default())
    };
    let candidate = Doc::new();
    apply_update_safe(&candidate, &current_state)?;
    apply_update_safe(&candidate, update_bytes)?;
    let size = candidate
        .transact()
        .encode_state_as_update_v1(&StateVector::default())
        .len();
    Some(size)
}

fn current_encoded_size(room: &DocRoom) -> Option<usize> {
    let doc = room.doc.read().ok()?;
    Some(
        doc.transact()
            .encode_state_as_update_v1(&StateVector::default())
            .len(),
    )
}

fn check_size_within_limit(room: &DocRoom, update_bytes: &[u8]) -> Option<bool> {
    let mut est = room.estimated_doc_bytes();
    if est == ESTIMATE_UNKNOWN {
        est = current_encoded_size(room)?;
        room.set_estimated_doc_bytes(est);
    }
    let upper_bound = est
        .saturating_add(update_bytes.len())
        .saturating_add(SIZE_ESTIMATE_HEADROOM);
    if upper_bound <= MAX_DOC_BYTES {
        return Some(true);
    }
    let exact = projected_document_size(room, update_bytes)?;
    if exact <= MAX_DOC_BYTES {
        room.set_estimated_doc_bytes(exact);
        Some(true)
    } else {
        Some(false)
    }
}

/// Durably accept one collaboration update using leader-follower single-partition
/// WAL group commit. Concurrent editors in the same room coalesce into a single
/// ScyllaDB unlogged batch and a single Yrs write transaction while preserving
/// strict WAL-before-memory durability.
pub async fn accept_update_batched<W>(
    wal: &W,
    doc_id: Uuid,
    client_id: Uuid,
    room: &DocRoom,
    update_bytes: &[u8],
) -> Result<Option<AcceptedUpdate>, NanoServiceError>
where
    W: WriteOpsBatch,
{
    if Update::decode_v1(update_bytes).is_err() {
        return Ok(None);
    }

    let (tx, mut rx) = oneshot::channel();
    room.push_pending_wal_op(PendingWalOp {
        client_id,
        update_bytes: update_bytes.to_vec(),
        reply: tx,
    });

    // Leader-follower: either our op was already drained by an active leader,
    // or we become the leader and flush the current batch under `update_gate`.
    let mut early_result = None;
    room.serialize_update(|| async {
        while room.has_pending_wal_ops() {
            if let Ok(res) = rx.try_recv() {
                early_result = Some(res);
                return;
            }
            let batch = room.drain_pending_wal_ops(MAX_WAL_BATCH_OPS, MAX_WAL_BATCH_BYTES);
            if batch.is_empty() {
                break;
            }
            flush_wal_batch(wal, doc_id, room, batch).await;
            if let Ok(res) = rx.try_recv() {
                early_result = Some(res);
                return;
            }
        }
    })
    .await;

    if let Some(res) = early_result {
        return res;
    }

    match rx.await {
        Ok(res) => res,
        Err(_) => Err(NanoServiceError::new(
            "WAL batch coordinator dropped reply",
            NanoServiceErrorStatus::InternalServerError,
        )),
    }
}

async fn flush_wal_batch<W>(wal: &W, doc_id: Uuid, room: &DocRoom, batch: Vec<PendingWalOp>)
where
    W: WriteOpsBatch,
{
    if room.is_closed() {
        for op in batch {
            drop(op.reply.send(Err(NanoServiceError::new(
                "Document deleted; update rejected",
                NanoServiceErrorStatus::NotFound,
            ))));
        }
        return;
    }

    let now = Utc::now();
    let mut valid_ops = Vec::with_capacity(batch.len());
    let mut wal_rows = Vec::with_capacity(batch.len());
    let mut projected_extra = 0usize;

    for op in batch {
        let mut est = room.estimated_doc_bytes();
        if est == ESTIMATE_UNKNOWN {
            let Some(measured) = current_encoded_size(room) else {
                drop(op.reply.send(Ok(None)));
                continue;
            };
            room.set_estimated_doc_bytes(measured);
            est = measured;
        }
        let upper_bound = est
            .saturating_add(projected_extra)
            .saturating_add(op.update_bytes.len())
            .saturating_add(SIZE_ESTIMATE_HEADROOM);
        if upper_bound > MAX_DOC_BYTES {
            let Some(exact) = projected_document_size(room, &op.update_bytes) else {
                drop(op.reply.send(Ok(None)));
                continue;
            };
            if exact.saturating_add(projected_extra) > MAX_DOC_BYTES {
                drop(op.reply.send(Err(NanoServiceError::new(
                    "Document size limit exceeded; update rejected",
                    NanoServiceErrorStatus::BadRequest,
                ))));
                continue;
            }
        }
        let sequence = room.next_operation_sequence();
        projected_extra = projected_extra.saturating_add(op.update_bytes.len());
        wal_rows.push(NewCollabOp {
            doc_id,
            sequence,
            op_id: Uuid::new_v4(),
            client_id: op.client_id,
            data: op.update_bytes.clone(),
            created_at: now,
        });
        valid_ops.push((sequence, op));
    }

    if valid_ops.is_empty() {
        return;
    }

    if let Err(err) = wal.write_ops_batch(wal_rows).await {
        let msg = err.message.clone();
        let status = err.status;
        for (_, op) in valid_ops {
            drop(
                op.reply
                    .send(Err(NanoServiceError::new(msg.clone(), status))),
            );
        }
        return;
    }

    // Apply all persisted updates in one Yrs write transaction.
    let mut results = Vec::with_capacity(valid_ops.len());
    {
        let doc = room
            .doc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut txn = doc.transact_mut();
        for (sequence, op) in valid_ops {
            let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let decoded = Update::decode_v1(&op.update_bytes).ok()?;
                txn.apply_update(decoded).ok()
            }))
            .ok()
            .flatten();
            if applied.is_some() {
                room.add_estimated_doc_bytes(op.update_bytes.len());
                room.increment_ops();
                results.push((
                    op.reply,
                    Ok(Some(AcceptedUpdate {
                        sequence,
                        data: op.update_bytes,
                    })),
                ));
            } else {
                results.push((
                    op.reply,
                    Err(NanoServiceError::new(
                        "Failed to apply persisted collaboration update",
                        NanoServiceErrorStatus::InternalServerError,
                    )),
                ));
            }
        }
    }

    for (reply, res) in results {
        drop(reply.send(res));
    }
}

/// Durably accept one collaboration update into WAL and in-memory Yrs state
/// under the room's ordering gate, without blocking on PostgreSQL projection.
pub async fn accept_update_wal_only<W>(
    wal: &W,
    doc_id: Uuid,
    client_id: Uuid,
    room: &DocRoom,
    update_bytes: &[u8],
) -> Result<Option<AcceptedUpdate>, NanoServiceError>
where
    W: WriteOp,
{
    let Ok(decoded_update) = Update::decode_v1(update_bytes) else {
        return Ok(None);
    };

    room.serialize_update(|| async {
        if room.is_closed() {
            return Err(NanoServiceError::new(
                "Document deleted; update rejected",
                NanoServiceErrorStatus::NotFound,
            ));
        }

        let Some(within_limit) = check_size_within_limit(room, update_bytes) else {
            return Ok(None);
        };
        if !within_limit {
            return Err(NanoServiceError::new(
                "Document size limit exceeded; update rejected",
                NanoServiceErrorStatus::BadRequest,
            ));
        }

        let sequence = room.next_operation_sequence();
        wal.write_op(NewCollabOp {
            doc_id,
            sequence,
            op_id: Uuid::new_v4(),
            client_id,
            data: update_bytes.to_vec(),
            created_at: Utc::now(),
        })
        .await?;

        let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let doc = room
                .doc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut txn = doc.transact_mut();
            txn.apply_update(decoded_update).ok()
        }))
        .ok()
        .flatten();
        if applied.is_none() {
            return Err(NanoServiceError::new(
                "Failed to apply persisted collaboration update",
                NanoServiceErrorStatus::InternalServerError,
            ));
        }

        room.add_estimated_doc_bytes(update_bytes.len());
        room.increment_ops();
        Ok(Some(AcceptedUpdate {
            sequence,
            data: update_bytes.to_vec(),
        }))
    })
    .await
}

/// Durably accept one collaboration update under the room's ordering gate.
///
/// WAL persistence is authoritative and must succeed before the in-memory
/// document changes. PostgreSQL plaintext is a revision-guarded projection;
/// projection failure does not invalidate an update already durable in WAL.
pub async fn accept_update<W, P>(
    wal: &W,
    projection: &P,
    doc_id: Uuid,
    client_id: Uuid,
    room: &DocRoom,
    update_bytes: &[u8],
) -> Result<Option<AcceptedUpdate>, NanoServiceError>
where
    W: WriteOp,
    P: ProjectDocumentContent,
{
    let Some(accepted) = accept_update_wal_only(wal, doc_id, client_id, room, update_bytes).await?
    else {
        return Ok(None);
    };

    let content = {
        let doc = room
            .doc
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        doc.get_or_insert_text("content")
            .get_string(&doc.transact())
    };
    if let Err(error) = projection
        .project_document_content(doc_id, content, accepted.sequence)
        .await
    {
        tracing::warn!(
            doc_id = %doc_id,
            sequence = accepted.sequence,
            %error,
            "content projection failed"
        );
    }

    Ok(Some(accepted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use yrs::{Doc, ReadTxn, StateVector, Text};

    type WalWrite = (i64, Vec<u8>);

    #[derive(Clone, Default)]
    struct Wal {
        writes: Arc<Mutex<Vec<WalWrite>>>,
        fail: bool,
    }

    impl WriteOp for Wal {
        async fn write_op(&self, op: NewCollabOp) -> Result<(), NanoServiceError> {
            if self.fail {
                return Err(NanoServiceError::new(
                    "injected WAL failure",
                    NanoServiceErrorStatus::InternalServerError,
                ));
            }
            self.writes.lock().unwrap().push((op.sequence, op.data));
            Ok(())
        }
    }

    impl WriteOpsBatch for Wal {
        async fn write_ops_batch(&self, ops: Vec<NewCollabOp>) -> Result<(), NanoServiceError> {
            if self.fail {
                return Err(NanoServiceError::new(
                    "injected WAL batch failure",
                    NanoServiceErrorStatus::InternalServerError,
                ));
            }
            let mut writes = self.writes.lock().unwrap();
            for op in ops {
                writes.push((op.sequence, op.data));
            }
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct Projection {
        value: Arc<Mutex<Option<(i64, String)>>>,
        fail: bool,
    }

    impl ProjectDocumentContent for Projection {
        async fn project_document_content(
            &self,
            _: Uuid,
            content: String,
            revision: i64,
        ) -> Result<bool, NanoServiceError> {
            if self.fail {
                return Err(NanoServiceError::new(
                    "injected projection failure",
                    NanoServiceErrorStatus::InternalServerError,
                ));
            }
            let mut value = self.value.lock().unwrap();
            if value
                .as_ref()
                .is_some_and(|(current_revision, _)| *current_revision >= revision)
            {
                return Ok(false);
            }
            *value = Some((revision, content));
            Ok(true)
        }
    }

    fn incremental_updates() -> (Vec<u8>, Vec<u8>) {
        let doc = Doc::new();
        let text = doc.get_or_insert_text("content");
        text.insert(&mut doc.transact_mut(), 0, "A");
        let after_a = doc.transact().state_vector();
        let first = doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        text.insert(&mut doc.transact_mut(), 1, "B");
        let second = doc.transact().encode_state_as_update_v1(&after_a);
        (first, second)
    }

    #[tokio::test]
    async fn oversized_update_is_rejected_before_wal_or_mutation() {
        let wal = Wal::default();
        let projection = Projection::default();
        let room = DocRoom::new();
        let initial = "x".repeat(crate::room::MAX_DOC_BYTES - 1024);
        {
            let doc = room
                .doc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            doc.get_or_insert_text("content")
                .insert(&mut doc.transact_mut(), 0, &initial);
        }
        let candidate = Doc::new();
        candidate.get_or_insert_text("content").insert(
            &mut candidate.transact_mut(),
            0,
            &"y".repeat(2048),
        );
        let update = candidate
            .transact()
            .encode_state_as_update_v1(&StateVector::default());

        let error = accept_update(
            &wal,
            &projection,
            Uuid::new_v4(),
            Uuid::new_v4(),
            &room,
            &update,
        )
        .await
        .err()
        .expect("oversized update must be rejected");

        assert_eq!(error.status, NanoServiceErrorStatus::BadRequest);
        assert_eq!(room.current_sequence(), 0);
        assert!(wal.writes.lock().unwrap().is_empty());
        assert!(projection.value.lock().unwrap().is_none());
        let content = {
            let doc = room
                .doc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            doc.get_or_insert_text("content")
                .get_string(&doc.transact())
        };
        assert_eq!(content, initial);
    }

    #[tokio::test]
    async fn wal_failure_does_not_mutate_room_or_projection() {
        let wal = Wal {
            fail: true,
            ..Default::default()
        };
        let projection = Projection::default();
        let room = DocRoom::new();
        let (update, _) = incremental_updates();

        assert!(
            accept_update(
                &wal,
                &projection,
                Uuid::new_v4(),
                Uuid::new_v4(),
                &room,
                &update,
            )
            .await
            .is_err()
        );
        assert_eq!(room.current_sequence(), 1, "failed sequence remains a gap");
        let content = {
            let doc = room
                .doc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            doc.get_or_insert_text("content")
                .get_string(&doc.transact())
        };
        assert_eq!(content, "");
        assert!(projection.value.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn concurrent_updates_receive_unique_sequences_and_project_merged_state() {
        let wal = Wal::default();
        let projection = Projection::default();
        let room = DocRoom::new();
        let doc_id = Uuid::new_v4();
        let (first, second) = incremental_updates();

        let (a, b) = tokio::join!(
            accept_update(&wal, &projection, doc_id, Uuid::new_v4(), &room, &first),
            accept_update(&wal, &projection, doc_id, Uuid::new_v4(), &room, &second),
        );
        assert!(a.unwrap().is_some());
        assert!(b.unwrap().is_some());

        let writes = wal.writes.lock().unwrap();
        assert_eq!(
            writes
                .iter()
                .map(|(sequence, _)| *sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            projection.value.lock().unwrap().as_ref().unwrap(),
            &(2, "AB".to_string())
        );
    }

    #[tokio::test]
    async fn projection_failure_keeps_wal_update_accepted_and_recoverable() {
        let wal = Wal::default();
        let projection = Projection {
            fail: true,
            ..Default::default()
        };
        let room = DocRoom::new();
        let (update, _) = incremental_updates();

        let accepted = accept_update(
            &wal,
            &projection,
            Uuid::new_v4(),
            Uuid::new_v4(),
            &room,
            &update,
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(accepted.sequence, 1);
        assert_eq!(wal.writes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn batched_updates_merge_concurrent_ops_and_rollback_on_wal_failure() {
        let wal = Wal::default();
        let room = DocRoom::new();
        let doc_id = Uuid::new_v4();
        let (first, second) = incremental_updates();

        let (a, b) = tokio::join!(
            accept_update_batched(&wal, doc_id, Uuid::new_v4(), &room, &first),
            accept_update_batched(&wal, doc_id, Uuid::new_v4(), &room, &second),
        );
        assert!(a.unwrap().is_some());
        assert!(b.unwrap().is_some());
        assert_eq!(wal.writes.lock().unwrap().len(), 2);

        let content = {
            let doc = room
                .doc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            doc.get_or_insert_text("content")
                .get_string(&doc.transact())
        };
        assert_eq!(content, "AB");

        let failing_wal = Wal {
            fail: true,
            ..Default::default()
        };
        let failing_room = DocRoom::new();
        assert!(
            accept_update_batched(&failing_wal, doc_id, Uuid::new_v4(), &failing_room, &first)
                .await
                .is_err()
        );
        let unchanged = {
            let doc = failing_room
                .doc
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            doc.get_or_insert_text("content")
                .get_string(&doc.transact())
        };
        assert_eq!(unchanged, "");
    }
}
