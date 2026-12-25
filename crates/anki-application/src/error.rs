use anki_domain::Invalid;

#[derive(Debug)]
pub struct AppError {
    pub status: u16,
    pub code: String,
    pub message: String,
}
pub(crate) type Result<T> = std::result::Result<T, AppError>;
impl AppError {
    pub(crate) fn new(status: u16, code: &str, message: &str) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }
}
impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for AppError {}
pub(crate) fn invalid(msg: &str) -> AppError {
    AppError::new(400, "invalid_request", msg)
}
pub(crate) fn conflict(msg: &str) -> AppError {
    AppError::new(409, "conflict", msg)
}
pub(crate) fn stale() -> AppError {
    AppError::new(
        412,
        "revision_conflict",
        "Revision changed. Reload and retry.",
    )
}
pub(crate) fn missing() -> AppError {
    AppError::new(404, "not_found", "Resource not found")
}
pub(crate) fn internal() -> AppError {
    AppError::new(500, "internal_error", "Database operation failed")
}
impl From<Invalid> for AppError {
    fn from(e: Invalid) -> Self {
        match e {
            Invalid::Field(msg) => invalid(msg),
            Invalid::Secret => Self::new(
                422,
                "secret_detected",
                "Remove potential credentials before saving",
            ),
        }
    }
}
impl From<sqlx::Error> for AppError {
    fn from(err: sqlx::Error) -> Self {
        match err {
            sqlx::Error::RowNotFound => missing(),
            sqlx::Error::Database(ref e) if e.is_unique_violation() => {
                conflict("Resource already exists")
            }
            sqlx::Error::Database(ref e) if e.is_foreign_key_violation() => {
                conflict("Invalid or referenced resource")
            }
            sqlx::Error::PoolTimedOut => Self::new(503, "busy", "Database busy. Retry later."),
            sqlx::Error::Database(ref e)
                if matches!(e.code().as_deref(), Some("5" | "6" | "517")) =>
            {
                Self::new(503, "busy", "Database busy. Retry later.")
            }
            _ => internal(),
        }
    }
}
