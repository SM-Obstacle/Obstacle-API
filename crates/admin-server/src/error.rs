//! The errors of the server, and how they are sent to the clients.

use actix_web::{HttpResponse, ResponseError, http::StatusCode};
use admin_proto::{ApiError, ErrorCode};
use records_lib::error::RecordsError;

/// The error of a route.
///
/// The internal errors are logged, and their details aren't sent to the client.
#[derive(Debug)]
pub struct ServerError(pub ApiError);

/// The result of a route.
pub type ServerResult<T> = Result<T, ServerError>;

impl ServerError {
    /// Builds an error.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self(ApiError::new(code, message))
    }

    /// The request is invalid.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadRequest, message)
    }

    /// The resource doesn't exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// The request conflicts with the current state.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    /// No valid session.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthorized, message)
    }

    /// The operation was cancelled.
    pub fn cancelled() -> Self {
        Self::new(
            ErrorCode::Cancelled,
            "the operation was cancelled, nothing was changed",
        )
    }

    /// An unexpected error: it is logged, and the client only sees a generic message.
    pub fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!("internal error: {error}");
        Self::new(ErrorCode::Internal, "internal error")
    }

    /// The code of the error.
    pub fn code(&self) -> ErrorCode {
        self.0.code
    }
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.0.code, self.0.message)
    }
}

impl ResponseError for ServerError {
    fn status_code(&self) -> StatusCode {
        StatusCode::from_u16(self.0.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status_code()).json(&self.0)
    }
}

impl From<RecordsError> for ServerError {
    fn from(error: RecordsError) -> Self {
        match error {
            RecordsError::PlayerNotFound(_)
            | RecordsError::MapNotFound(_)
            | RecordsError::EventNotFound(_)
            | RecordsError::EventEditionNotFound(..)
            | RecordsError::MapNotInEventEdition(..) => Self::not_found(error.to_string()),
            RecordsError::ExternalRequest(e) => {
                tracing::warn!("external request failed: {e}");
                Self::new(
                    ErrorCode::Upstream,
                    format!("a request to ManiaExchange failed: {e}"),
                )
            }
            other => Self::internal(other),
        }
    }
}

impl From<sea_orm::DbErr> for ServerError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::internal(error)
    }
}

impl From<deadpool_redis::redis::RedisError> for ServerError {
    fn from(error: deadpool_redis::redis::RedisError) -> Self {
        Self::internal(error)
    }
}

impl From<deadpool_redis::PoolError> for ServerError {
    fn from(error: deadpool_redis::PoolError) -> Self {
        Self::internal(error)
    }
}
