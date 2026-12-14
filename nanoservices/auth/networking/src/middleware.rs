use actix_web::{HttpMessage, HttpRequest};
use kernel::JwtClaims;
use utils::errors::{NanoServiceError, NanoServiceErrorStatus};

pub async fn extract_jwt(req: &HttpRequest) -> Result<JwtClaims, NanoServiceError> {
    if let Some(claims) = req.extensions().get::<JwtClaims>() {
        return Ok(claims.clone());
    }
    let auth_header = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            tracing::warn!("request rejected: missing authorization header");
            NanoServiceError::new(
                "Missing authorization header",
                NanoServiceErrorStatus::Unauthorized,
            )
        })?;

    let token = auth_header.strip_prefix("Bearer ").ok_or_else(|| {
        tracing::warn!("request rejected: invalid authorization header format");
        NanoServiceError::new(
            "Invalid authorization header format",
            NanoServiceErrorStatus::Unauthorized,
        )
    })?;
    auth_core::jwt::verify_jwt(token)
}

pub async fn extract_verified_jwt(req: &HttpRequest) -> Result<JwtClaims, NanoServiceError> {
    let claims = extract_jwt(req).await?;
    auth_core::jwt::require_verified(&claims)?;
    Ok(claims)
}
