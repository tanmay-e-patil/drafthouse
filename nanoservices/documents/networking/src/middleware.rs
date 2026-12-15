use actix_web::{HttpMessage, HttpRequest};
use kernel::JwtClaims;
use utils::errors::{NanoServiceError, NanoServiceErrorStatus};

pub async fn extract_verified_jwt(req: &HttpRequest) -> Result<JwtClaims, NanoServiceError> {
    if let Some(claims) = req.extensions().get::<JwtClaims>().cloned() {
        auth_core::jwt::require_verified(&claims)?;
        return Ok(claims);
    }
    let auth_header = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            NanoServiceError::new(
                "Missing authorization header",
                NanoServiceErrorStatus::Unauthorized,
            )
        })?;

    let token = auth_header.strip_prefix("Bearer ").ok_or_else(|| {
        NanoServiceError::new(
            "Invalid authorization header format",
            NanoServiceErrorStatus::Unauthorized,
        )
    })?;
    let claims = auth_core::jwt::verify_jwt(token)?;
    auth_core::jwt::require_verified(&claims)?;
    Ok(claims)
}

pub async fn extract_optional_verified_jwt(
    req: &HttpRequest,
) -> Result<Option<JwtClaims>, NanoServiceError> {
    match req.headers().get("Authorization") {
        Some(_) => extract_verified_jwt(req).await.map(Some),
        None => Ok(None),
    }
}
