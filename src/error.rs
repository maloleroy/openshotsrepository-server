use axum::{
    Json,
    http::{HeaderValue, StatusCode, header::WWW_AUTHENTICATE},
    response::{IntoResponse, Response},
};
use serde_json::json;
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// Also the answer for a private record of someone else: nothing may tell them apart.
    #[error("resource not found")]
    NotFound,
    #[error("this request needs an API key: send it as Authorization: Bearer")]
    MissingKey,
    /// Does not say more, and never repeats the key.
    #[error(
        "invalid API key: it is unknown, expired or revoked, or its account is disabled. \
         Without a key, only public data can be read"
    )]
    InvalidKey,
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Conflict(String),
    #[error("this public record was withdrawn: {0}")]
    Withdrawn(String),
    #[error("{0}")]
    TooLarge(String),
    #[error("database error")]
    Database(#[from] sqlx::Error),
    #[error("invalid JSON")]
    Json(#[from] serde_json::Error),
}
pub fn bad(message: impl Into<String>) -> AppError {
    AppError::BadRequest(message.into())
}
/// Status and message for an error that the database raised about the content of a request.
fn refused(error: &sqlx::Error) -> Option<(StatusCode, String)> {
    let error = error.as_database_error()?;
    let code = error.code()?;
    Some(match &*code {
        // Raised by the triggers, see migrations 0007 and 0010.
        "OSR01" => (StatusCode::BAD_REQUEST, error.message().into()),
        "OSR02" => (StatusCode::CONFLICT, error.message().into()),
        "23503" | "23514" => (StatusCode::BAD_REQUEST, "invalid content".into()),
        "23505" | "55000" => (StatusCode::CONFLICT, "conflict with a stored record".into()),
        // Values that do not fit their type.
        code if code.starts_with("22") => (StatusCode::BAD_REQUEST, "invalid value".into()),
        _ => return None,
    })
}
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::NotFound => (StatusCode::NOT_FOUND, self.to_string()),
            Self::MissingKey | Self::InvalidKey => (StatusCode::UNAUTHORIZED, self.to_string()),
            Self::Forbidden(_) => (StatusCode::FORBIDDEN, self.to_string()),
            Self::BadRequest(_) | Self::Json(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            Self::Conflict(_) => (StatusCode::CONFLICT, self.to_string()),
            Self::Withdrawn(_) => (StatusCode::GONE, self.to_string()),
            Self::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, self.to_string()),
            Self::Database(error) => refused(error).unwrap_or_else(|| {
                tracing::error!(%error, "database failure");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal database error".into(),
                )
            }),
        };
        let mut body = json!({"error": message});
        if let Self::Withdrawn(reason) = &self {
            body["reason"] = json!(reason);
        }
        let mut response = (status, Json(body)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}
