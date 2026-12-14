use actix_web::{HttpRequest, HttpResponse, web};
use collab_core::{DocStore, awareness_last_active_to_datetime};
use dal::postgres_txs::SqlxPostGresDescriptor;
use kernel::{
    CreateDocumentRequest, CreateInviteLinkRequest, DocumentContentResponse, DocumentCursor,
    DocumentPresencePeer, DocumentPresenceResponse, MemberRole, UpdateDocumentRequest,
    UpdateMemberRoleRequest, WsTicketResponse,
};
use utils::errors::{NanoServiceError, NanoServiceErrorStatus};
use uuid::Uuid;

type DalData = web::Data<SqlxPostGresDescriptor>;
type DocStoreData = web::Data<DocStore>;

fn get_dal(req: &HttpRequest) -> Result<&SqlxPostGresDescriptor, NanoServiceError> {
    req.app_data::<DalData>()
        .ok_or_else(|| {
            NanoServiceError::new(
                "Server misconfigured: DAL not available",
                NanoServiceErrorStatus::InternalServerError,
            )
        })
        .map(|d| d.get_ref())
}

fn get_doc_store(req: &HttpRequest) -> Result<&DocStore, NanoServiceError> {
    req.app_data::<DocStoreData>()
        .ok_or_else(|| {
            NanoServiceError::new(
                "Server misconfigured: DocStore not available",
                NanoServiceErrorStatus::InternalServerError,
            )
        })
        .map(|d| d.get_ref())
}

pub async fn create_document(
    req: HttpRequest,
    body: web::Json<CreateDocumentRequest>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    tracing::debug!(user_id = %claims.sub, "create_document");
    let doc = documents_core::create_document(
        dal,
        claims.sub,
        body.title.as_deref().unwrap_or("Untitled"),
    )
    .await?;
    Ok(HttpResponse::Created().json(doc))
}

pub async fn list_documents(
    req: HttpRequest,
    query: web::Query<ListDocumentsQuery>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let cursor = query
        .cursor
        .as_deref()
        .map(|value| {
            DocumentCursor::decode(value).ok_or_else(|| {
                NanoServiceError::new("Invalid cursor format", NanoServiceErrorStatus::BadRequest)
            })
        })
        .transpose()?;
    let limit = query.limit.map(|l| l as i64);
    let result = documents_core::list_documents(dal, claims.sub, cursor, limit).await?;
    Ok(HttpResponse::Ok().json(result))
}

pub async fn get_document(
    req: HttpRequest,
    path: web::Path<Uuid>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_optional_verified_jwt(&req).await?;
    let user_id = claims.map(|c| c.sub);
    let (doc, member_role) = dal
        .get_document_with_member_role(*path, user_id)
        .await?
        .ok_or_else(|| {
            NanoServiceError::new("Document not found", NanoServiceErrorStatus::NotFound)
        })?;
    let role = resolve_role_from_row(doc.owner_id, doc.is_public, user_id, member_role)?;
    Ok(HttpResponse::Ok().json(DocumentResponse::from_doc(doc, role.as_response_role())))
}

fn resolve_role_from_row(
    owner_id: Uuid,
    is_public: bool,
    user_id: Option<Uuid>,
    member_role: Option<MemberRole>,
) -> Result<documents_core::DocumentAccessRole, NanoServiceError> {
    if let Some(uid) = user_id {
        if owner_id == uid {
            return Ok(documents_core::DocumentAccessRole::Owner);
        }
        if let Some(mr) = member_role {
            return Ok(match mr {
                MemberRole::Editor => documents_core::DocumentAccessRole::Editor,
                MemberRole::Viewer => documents_core::DocumentAccessRole::Viewer,
            });
        }
    }
    if is_public {
        return Ok(documents_core::DocumentAccessRole::PublicViewer);
    }
    let (message, status) = if user_id.is_some() {
        (
            "You do not have access to this document",
            NanoServiceErrorStatus::Forbidden,
        )
    } else {
        (
            "Authentication required to access this document",
            NanoServiceErrorStatus::Unauthorized,
        )
    };
    Err(NanoServiceError::new(message, status))
}

pub async fn update_document(
    req: HttpRequest,
    path: web::Path<Uuid>,
    body: web::Json<UpdateDocumentRequest>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    tracing::debug!(user_id = %claims.sub, "update_document");
    let doc_id = *path;
    let title = body.title.as_ref().map(|t| t.trim().to_string());
    let updated = match dal
        .update_document_if_owner(doc_id, claims.sub, title, body.is_public)
        .await?
    {
        Some(doc) => doc,
        None => {
            // Distinguish 404 NotFound from 403 Forbidden only on the error path.
            let _ = documents_core::get_document(dal, doc_id).await?;
            return Err(NanoServiceError::new(
                "Only the document owner can update it",
                NanoServiceErrorStatus::Forbidden,
            ));
        }
    };

    documents_core::publish_document_update_events(
        &updated,
        body.title.is_some(),
        body.is_public.is_some(),
    );

    Ok(HttpResponse::Ok().json(updated))
}

pub async fn delete_document(
    req: HttpRequest,
    path: web::Path<Uuid>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    tracing::debug!(user_id = %claims.sub, doc_id = %path, "delete_document");
    documents_core::delete_document(dal, *path, claims.sub).await?;
    Ok(HttpResponse::NoContent().finish())
}

pub async fn get_document_presence(
    req: HttpRequest,
    path: web::Path<Uuid>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let doc_store = get_doc_store(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let doc_id = *path;

    documents_core::ensure_document_access(dal, doc_id, claims.sub).await?;

    let cutoff_ms = chrono::Utc::now().timestamp_millis() - 5 * 60_000;
    let data = doc_store
        .get(&doc_id)
        .map(|entry| {
            entry
                .presence_peers()
                .into_iter()
                .filter(|peer| peer.last_active_ms > cutoff_ms)
                .filter_map(|peer| {
                    awareness_last_active_to_datetime(peer.last_active_ms).map(|last_active| {
                        DocumentPresencePeer {
                            user_id: peer.user_id,
                            name: peer.name,
                            color: peer.color,
                            last_active,
                        }
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(HttpResponse::Ok().json(DocumentPresenceResponse { data }))
}

#[derive(serde::Deserialize)]
pub struct ListDocumentsQuery {
    pub cursor: Option<String>,
    pub limit: Option<i32>,
}

#[derive(serde::Serialize)]
struct DocumentResponse {
    id: Uuid,
    owner_id: Uuid,
    title: String,
    is_public: bool,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    access_role: &'static str,
}

impl DocumentResponse {
    fn from_doc(doc: kernel::Document, access_role: &'static str) -> Self {
        Self {
            id: doc.id,
            owner_id: doc.owner_id,
            title: doc.title,
            is_public: doc.is_public,
            created_at: doc.created_at,
            updated_at: doc.updated_at,
            access_role,
        }
    }
}

pub async fn get_document_content(
    req: HttpRequest,
    path: web::Path<Uuid>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_optional_verified_jwt(&req).await?;
    let user_id = claims.map(|c| c.sub);
    let row = dal
        .get_document_content_with_access(*path, user_id)
        .await?
        .ok_or_else(|| {
            NanoServiceError::new("Document not found", NanoServiceErrorStatus::NotFound)
        })?;
    let _ = resolve_role_from_row(row.owner_id, row.is_public, user_id, row.member_role)?;
    Ok(HttpResponse::Ok().json(DocumentContentResponse {
        content: row.content.unwrap_or_default(),
    }))
}

pub async fn issue_ws_ticket(
    req: HttpRequest,
    path: web::Path<Uuid>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let doc_id = *path;
    tracing::debug!(user_id = %claims.sub, doc_id = %doc_id, "issue_ws_ticket");
    let (doc, member_role) = dal
        .get_document_with_member_role(doc_id, Some(claims.sub))
        .await?
        .ok_or_else(|| {
            NanoServiceError::new("Document not found", NanoServiceErrorStatus::NotFound)
        })?;
    let role = resolve_role_from_row(doc.owner_id, doc.is_public, Some(claims.sub), member_role)?;
    let readonly = !matches!(
        role,
        documents_core::DocumentAccessRole::Owner | documents_core::DocumentAccessRole::Editor
    );
    let ticket = auth_core::ws_capability::create_ws_capability(claims.sub, doc_id, readonly)?;
    Ok(HttpResponse::Created().json(WsTicketResponse { ticket }))
}

pub async fn create_invite_link(
    req: HttpRequest,
    path: web::Path<Uuid>,
    body: web::Json<CreateInviteLinkRequest>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let link = documents_core::create_invite_link(dal, *path, claims.sub, &body).await?;
    Ok(HttpResponse::Created().json(link))
}

pub async fn list_invite_links(
    req: HttpRequest,
    path: web::Path<Uuid>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let links = documents_core::list_invite_links(dal, *path, claims.sub).await?;
    Ok(HttpResponse::Ok().json(links))
}

pub async fn revoke_invite_link(
    req: HttpRequest,
    path: web::Path<(Uuid, String)>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let (doc_id, token) = path.into_inner();
    documents_core::revoke_invite_link(dal, doc_id, claims.sub, &token).await?;
    Ok(HttpResponse::NoContent().finish())
}

pub async fn accept_invite(
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    tracing::debug!(user_id = %claims.sub, doc_id = %path, "accept_invite");
    let member = documents_core::accept_invite(dal, &path, claims.sub).await?;
    Ok(HttpResponse::Ok().json(member))
}

pub async fn list_members(
    req: HttpRequest,
    path: web::Path<Uuid>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let members = documents_core::list_members(dal, *path, claims.sub).await?;
    Ok(HttpResponse::Ok().json(members))
}

pub async fn remove_member(
    req: HttpRequest,
    path: web::Path<(Uuid, Uuid)>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let (doc_id, user_id) = path.into_inner();
    documents_core::remove_member(dal, doc_id, claims.sub, user_id).await?;
    Ok(HttpResponse::NoContent().finish())
}

pub async fn update_member_role(
    req: HttpRequest,
    path: web::Path<(Uuid, Uuid)>,
    body: web::Json<UpdateMemberRoleRequest>,
) -> Result<HttpResponse, NanoServiceError> {
    let dal = get_dal(&req)?;
    let claims = crate::middleware::extract_verified_jwt(&req).await?;
    let (doc_id, user_id) = path.into_inner();
    let member =
        documents_core::update_member_role(dal, doc_id, claims.sub, user_id, &body).await?;
    Ok(HttpResponse::Ok().json(member))
}
