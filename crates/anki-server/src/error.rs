use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

pub const REINDEX_GUIDANCE: &str =
    "Search reindex in progress. Retry in a few seconds with the same request and idempotency key.";
pub const RETRY_SECONDS: u16 = 3;

#[cfg_attr(test, derive(Debug))]
pub(crate) struct Error(StatusCode, String, String);
pub(crate) type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(status: StatusCode, code: &str, message: &str) -> Self {
        Self(status, code.into(), message.into())
    }
    pub fn invalid(message: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid credential is required",
        )
    }
    pub fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", "Access denied")
    }
    pub fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!(error = %e, "server operation failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Server operation failed",
        )
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Self::internal(e)
    }
}
impl From<anki_application::AppError> for Error {
    fn from(e: anki_application::AppError) -> Self {
        let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if status == StatusCode::SERVICE_UNAVAILABLE && e.code == "reindexing" {
            // Return fixed public guidance even if the application adds diagnostic details.
            return Self(status, e.code, REINDEX_GUIDANCE.into());
        }
        if status.is_server_error() {
            tracing::error!(code = %e.code, "application operation failed");
            return Self(status, e.code, "Application operation failed".into());
        }
        Self(status, e.code, e.message)
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut response = (
            self.0,
            Json(json!({"error":{"code":self.1,"message":self.2}})),
        )
            .into_response();
        if self.0 == StatusCode::SERVICE_UNAVAILABLE && self.1 == "reindexing" {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(RETRY_SECONDS));
        }
        response
    }
}
