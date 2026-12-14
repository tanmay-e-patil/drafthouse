use actix_web::{HttpRequest, HttpResponse, web};
use bytes::Bytes;
use collab_core::room::{AwarenessPeer, DocRoom, MAX_MSG_BYTES, get_or_create_room};
use collab_core::snapshot::{persist_snapshot, restore_room};
use collab_core::{
    CollabMessage, DocStore, accept_update_batched, decode_message, encode_full_sync_step2,
    encode_sync_step1, encode_sync_step2, encode_update,
};
use dal::{
    DeleteSnapshot, GetDocumentById, GetDocumentContent, ProjectDocumentContent,
    ReadLatestSnapshot, ScyllaDescriptor, WriteOpsBatch, WriteSnapshot,
    postgres_txs::SqlxPostGresDescriptor,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use tracing::{info, warn};
use utils::errors::NanoServiceErrorStatus;
use uuid::Uuid;
use yrs::sync::AwarenessUpdate;
use yrs::updates::decoder::Decode;
use yrs::{GetString, Text, Transact};

const PROJECTION_COALESCE_INTERVAL: Duration = Duration::from_millis(500);

fn ensure_projection_worker<P>(room: &Arc<DocRoom>, doc_id: Uuid, projection: P)
where
    P: ProjectDocumentContent + Send + Sync + 'static,
{
    if !room.try_start_projection_worker() {
        return;
    }
    let weak_room = Arc::downgrade(room);
    let notify = Arc::clone(room.projection_notify());
    tokio::spawn(async move {
        loop {
            notify.notified().await;
            let Some(room) = weak_room.upgrade() else {
                break;
            };
            if room.is_closed() {
                break;
            }
            if room.connection_count() > 0 {
                drop(room);
                tokio::time::sleep(PROJECTION_COALESCE_INTERVAL).await;
            } else {
                drop(room);
            }
            let Some(room) = weak_room.upgrade() else {
                break;
            };
            if !room.take_projection_dirty() {
                continue;
            }
            if room.is_closed() {
                break;
            }
            let sequence = room.current_sequence();
            let content = {
                let doc = room.doc.read().unwrap_or_else(PoisonError::into_inner);
                doc.get_or_insert_text("content")
                    .get_string(&doc.transact())
            };
            if let Err(error) = projection
                .project_document_content(doc_id, content, sequence)
                .await
            {
                tracing::warn!(doc_id = %doc_id, sequence, %error, "content projection failed");
                // Keep dirty so a subsequent edit or disconnect retries projection.
                room.mark_projection_dirty();
            }
        }
    });
}

#[derive(Clone, Copy)]
struct ConnectionMeta {
    doc_id: Uuid,
    client_id: Uuid,
    user_id: Option<Uuid>,
    connection_id: u64,
    is_readonly: bool,
}

struct ConnectionGuard {
    room: Arc<DocRoom>,
    connection_id: u64,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.room.remove_connection_awareness(self.connection_id);
        self.room.remove_connection();
    }
}

pub async fn ws_handler(
    req: HttpRequest,
    stream: web::Payload,
    path: web::Path<Uuid>,
    query: web::Query<WsQuery>,
) -> Result<HttpResponse, actix_web::Error> {
    let doc_id = *path;

    let pg_dal = req
        .app_data::<web::Data<SqlxPostGresDescriptor>>()
        .ok_or_else(|| actix_web::error::ErrorInternalServerError("DAL not configured"))?;

    // Authenticated connections use signed short-lived capability tokens.
    // Public no-ticket viewers still hit Postgres once to confirm the doc is public.
    let (user_id, is_readonly) = if let Some(raw_token) = &query.ticket {
        let claims =
            auth_core::ws_capability::verify_ws_capability(raw_token).map_err(|error| {
                warn!(%error, "WebSocket capability validation failed");
                actix_web::error::ErrorUnauthorized("Invalid or expired ticket")
            })?;

        if claims.doc_id != doc_id {
            return Ok(HttpResponse::Unauthorized().body("Ticket doc mismatch"));
        }

        let Some((doc, member_role)) = pg_dal
            .get_document_with_member_role(doc_id, Some(claims.sub))
            .await
            .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?
        else {
            return Ok(HttpResponse::NotFound().body("Document not found"));
        };

        let currently_readonly = if doc.owner_id == claims.sub {
            false
        } else if let Some(role) = member_role {
            matches!(role, kernel::MemberRole::Viewer)
        } else if doc.is_public {
            true
        } else {
            return Ok(HttpResponse::Unauthorized().body("Document access revoked"));
        };

        // A stale capability may retain fewer privileges, but never more, than
        // the current document policy grants.
        (Some(claims.sub), claims.readonly || currently_readonly)
    } else {
        let doc = pg_dal
            .get_document_by_id(doc_id)
            .await
            .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;

        match doc {
            Some(doc) if doc.is_public => (None, true),
            Some(_) => return Ok(HttpResponse::Unauthorized().body("Document is not public")),
            None => return Ok(HttpResponse::NotFound().body("Document not found")),
        }
    };

    let scylla_dal = req
        .app_data::<web::Data<ScyllaDescriptor>>()
        .ok_or_else(|| actix_web::error::ErrorInternalServerError("Scylla DAL not configured"))?
        .get_ref()
        .clone();

    let doc_store = req
        .app_data::<web::Data<DocStore>>()
        .ok_or_else(|| actix_web::error::ErrorInternalServerError("DocStore not configured"))?
        .clone();

    let room = get_or_create_room(&doc_store, doc_id);
    room.ensure_initialized(|| async {
        if !restore_room(&scylla_dal, doc_id, &room).await?
            && let Some(content) = pg_dal.get_document_content(doc_id).await?
            && !content.is_empty()
        {
            let doc = room.doc.write().unwrap_or_else(PoisonError::into_inner);
            doc.get_or_insert_text("content")
                .insert(&mut doc.transact_mut(), 0, &content);
        }
        Ok::<(), utils::errors::NanoServiceError>(())
    })
    .await
    .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;

    // Validate the WebSocket upgrade before consuming a room connection slot.
    let (response, mut session, msg_stream) = actix_ws::handle(&req, stream)?;

    if !room.add_connection() {
        return Ok(HttpResponse::TooManyRequests().body("Editor cap reached (max 100)"));
    }

    let mut msg_stream = msg_stream
        .max_frame_size(MAX_MSG_BYTES)
        .aggregate_continuations()
        .max_continuation_size(MAX_MSG_BYTES);

    let room_clone = room.clone();
    let pg_projection = pg_dal.get_ref().clone();
    let mut broadcast_rx = room.tx.subscribe();
    let mut access_rx = room.subscribe_to_access_changes();
    let connection_id = Uuid::new_v4().as_u128() as u64;
    let connection_guard = ConnectionGuard {
        room: room.clone(),
        connection_id,
    };

    actix_web::rt::spawn(async move {
        let client_id = user_id.unwrap_or_else(Uuid::new_v4);
        let meta = ConnectionMeta {
            doc_id,
            client_id,
            user_id,
            connection_id,
            is_readonly,
        };

        // Editors exchange state vectors in both directions so reconnecting
        // clients upload offline edits. Read-only clients only receive state.
        {
            let initial_sync = {
                let doc = room_clone
                    .doc
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                if is_readonly {
                    encode_full_sync_step2(&doc)
                } else {
                    encode_sync_step1(&doc)
                }
            };
            drop(session.binary(Bytes::from(initial_sync)).await);
        }

        info!(doc_id = %doc_id, client_id = %client_id, "WS connected");

        loop {
            tokio::select! {
                // Incoming message from this client
                msg = msg_stream.next() => {
                    match msg {
                        Some(Ok(actix_ws::AggregatedMessage::Binary(data))) => {
                            if data.len() > MAX_MSG_BYTES {
                                warn!(doc_id = %doc_id, "message too large ({} bytes), dropping", data.len());
                                break;
                            }
                            if !handle_binary(
                                &data,
                                meta,
                                &room_clone,
                                &mut session,
                                &scylla_dal,
                                &pg_projection,
                            )
                            .await
                            {
                                return;
                            }
                        }
                        Some(Ok(actix_ws::AggregatedMessage::Ping(payload))) => {
                            drop(session.pong(&payload).await);
                        }
                        Some(Ok(actix_ws::AggregatedMessage::Close(_))) | None => break,
                        Some(Err(error)) => {
                            warn!(doc_id = %doc_id, %error, "WebSocket protocol error; closing client");
                            break;
                        }
                        Some(Ok(_)) => {}
                    }
                }
                // Broadcast from other clients
                broadcast = broadcast_rx.recv() => {
                    match broadcast {
                        Ok(bytes) => {
                            drop(session.binary(bytes).await);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(doc_id = %doc_id, skipped, "client lagged; sending full resync");
                            // Start a fresh subscription before snapshotting. Updates concurrent
                            // with the snapshot are then either included in it, queued afterward,
                            // or both (CRDT updates are idempotent).
                            broadcast_rx = room_clone.tx.subscribe();
                            let full_sync = {
                                let doc = room_clone
                                    .doc
                                    .read()
                                    .unwrap_or_else(PoisonError::into_inner);
                                encode_full_sync_step2(&doc)
                            };
                            if session.binary(Bytes::from(full_sync)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                access_change = access_rx.recv() => {
                    match access_change {
                        Ok(change) if change.disconnects(meta.user_id) => break,
                        Ok(_) => {}
                        // Missing an authorization event is unsafe, so force a
                        // reconnect that revalidates access against Postgres.
                        Err(_) => break,
                    }
                }
            }
        }

        drop(connection_guard);
        drop(session.close(None).await);
        info!(doc_id = %doc_id, client_id = %client_id, "WS disconnected");
    });

    Ok(response)
}

async fn handle_binary<D, P>(
    data: &[u8],
    meta: ConnectionMeta,
    room: &Arc<DocRoom>,
    session: &mut actix_ws::Session,
    dal: &D,
    projection: &P,
) -> bool
where
    D: WriteOpsBatch
        + WriteSnapshot
        + ReadLatestSnapshot
        + DeleteSnapshot
        + Clone
        + Send
        + Sync
        + 'static,
    P: ProjectDocumentContent + Clone + Send + Sync + 'static,
{
    match decode_message(data) {
        CollabMessage::SyncStep1(sv_bytes) => {
            let step2 = {
                let doc = room.doc.read().unwrap_or_else(PoisonError::into_inner);
                encode_sync_step2(&doc, &sv_bytes)
            };
            drop(session.binary(Bytes::from(step2)).await);
            true
        }
        CollabMessage::Update(update_bytes) | CollabMessage::SyncStep2(update_bytes) => {
            if meta.is_readonly {
                return true;
            }
            match accept_update_batched(dal, meta.doc_id, meta.client_id, room, &update_bytes).await
            {
                Ok(Some(accepted)) => {
                    let broadcast_msg = Bytes::from(encode_update(&accepted.data));
                    drop(room.tx.send(broadcast_msg));

                    ensure_projection_worker(room, meta.doc_id, projection.clone());
                    room.mark_projection_dirty();

                    if room.should_snapshot() && room.try_begin_snapshot() {
                        let dal = dal.clone();
                        let room = Arc::clone(room);
                        let doc_id = meta.doc_id;
                        tokio::spawn(async move {
                            persist_snapshot(&dal, doc_id, &room).await;
                            room.finish_snapshot();
                        });
                    }
                    true
                }
                Ok(None) => {
                    warn!(doc_id = %meta.doc_id, "malformed update bytes, dropping client");
                    false
                }
                Err(error) if error.status == NanoServiceErrorStatus::BadRequest => {
                    warn!(doc_id = %meta.doc_id, %error, "document policy rejected update");
                    if let Err(close_error) = session
                        .clone()
                        .close(Some(actix_ws::CloseReason {
                            code: actix_ws::CloseCode::Size,
                            description: Some("Document size limit exceeded".into()),
                        }))
                        .await
                    {
                        warn!(doc_id = %meta.doc_id, %close_error, "failed to send size-limit close frame");
                    }
                    false
                }
                Err(error) => {
                    warn!(doc_id = %meta.doc_id, %error, "WAL write failed; update rejected");
                    true
                }
            }
        }
        CollabMessage::Awareness(aw_bytes) => {
            let updates = awareness_updates_from_bytes(&aw_bytes, meta.user_id);
            if !updates.is_empty() {
                room.apply_awareness_update(meta.connection_id, updates);
            }
            // Forward awareness to all other clients
            let mut buf = vec![1u8];
            let len = aw_bytes.len();
            // write varint length
            let mut n = len;
            loop {
                let b = (n & 0x7F) as u8;
                n >>= 7;
                if n == 0 {
                    buf.push(b);
                    break;
                } else {
                    buf.push(b | 0x80);
                }
            }
            buf.extend_from_slice(&aw_bytes);
            drop(room.tx.send(Bytes::from(buf)));
            true
        }
        CollabMessage::Unknown => {
            warn!(doc_id = %meta.doc_id, "malformed collaboration message; dropping client");
            false
        }
    }
}

fn awareness_updates_from_bytes(
    data: &[u8],
    user_id: Option<Uuid>,
) -> Vec<(u64, u32, Option<AwarenessPeer>)> {
    let update = match AwarenessUpdate::decode_v1(data) {
        Ok(update) => update,
        Err(_) => return Vec::new(),
    };

    update
        .clients
        .into_iter()
        .filter_map(|(client_id, entry)| {
            if entry.json.as_ref() == "null" {
                return Some((client_id, entry.clock, None));
            }

            let payload: AwarenessUserEnvelope = serde_json::from_str(&entry.json).ok()?;
            Some((
                client_id,
                entry.clock,
                Some(AwarenessPeer {
                    user_id,
                    name: payload.user.name,
                    color: payload.user.color,
                    last_active_ms: payload.user.last_active,
                }),
            ))
        })
        .collect()
}

#[derive(Deserialize)]
struct AwarenessUserEnvelope {
    user: AwarenessUser,
}

#[derive(Deserialize)]
struct AwarenessUser {
    name: String,
    color: String,
    #[serde(rename = "lastActive")]
    #[serde(deserialize_with = "deserialize_i64")]
    last_active: i64,
}

fn deserialize_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| serde::de::Error::custom("expected i64 number")),
        Value::String(s) => s
            .parse::<i64>()
            .map_err(|error| serde::de::Error::custom(format!("expected i64 string: {error}"))),
        _ => Err(serde::de::Error::custom("expected integer lastActive")),
    }
}

#[derive(serde::Deserialize)]
pub struct WsQuery {
    pub ticket: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::sync::AwarenessUpdate;
    use yrs::sync::awareness::AwarenessUpdateEntry;
    use yrs::updates::encoder::Encode;

    #[test]
    fn awareness_updates_from_bytes_reads_user_payload() {
        let mut clients = std::collections::HashMap::new();
        clients.insert(
            7,
            AwarenessUpdateEntry {
                clock: 1,
                json: r##"{"user":{"name":"alice","color":"#E53E3E","lastActive":1700000000000}}"##
                    .into(),
            },
        );
        let bytes = AwarenessUpdate { clients }.encode_v1();

        let authenticated_user_id = Uuid::new_v4();
        let updates = awareness_updates_from_bytes(&bytes, Some(authenticated_user_id));
        let (client_id, clock, peer) = &updates[0];
        let peer = peer.as_ref().unwrap();
        assert_eq!(*client_id, 7);
        assert_eq!(*clock, 1);
        assert_eq!(peer.user_id, Some(authenticated_user_id));
        assert_eq!(peer.name, "alice");
        assert_eq!(peer.color, "#E53E3E");
        assert_eq!(peer.last_active_ms, 1_700_000_000_000);
    }

    #[test]
    fn awareness_updates_from_bytes_preserves_null_state() {
        let mut clients = std::collections::HashMap::new();
        clients.insert(
            7,
            AwarenessUpdateEntry {
                clock: 2,
                json: "null".into(),
            },
        );
        let bytes = AwarenessUpdate { clients }.encode_v1();
        let updates = awareness_updates_from_bytes(&bytes, Some(Uuid::new_v4()));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, 7);
        assert_eq!(updates[0].1, 2);
        assert!(updates[0].2.is_none());
    }

    #[test]
    fn awareness_updates_from_bytes_keeps_multiple_clients() {
        let mut clients = std::collections::HashMap::new();
        clients.insert(
            7,
            AwarenessUpdateEntry {
                clock: 1,
                json: r##"{"user":{"name":"alice","color":"#E53E3E","lastActive":1700000000000}}"##
                    .into(),
            },
        );
        clients.insert(
            9,
            AwarenessUpdateEntry {
                clock: 1,
                json: r##"{"user":{"name":"bob","color":"#3182CE","lastActive":1700000001000}}"##
                    .into(),
            },
        );
        let bytes = AwarenessUpdate { clients }.encode_v1();
        let updates = awareness_updates_from_bytes(&bytes, None);
        assert_eq!(updates.len(), 2);
        assert!(
            updates
                .iter()
                .all(|(_, _, peer)| peer.as_ref().unwrap().user_id.is_none())
        );
    }
}
