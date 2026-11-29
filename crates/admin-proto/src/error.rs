//! The errors returned by the server.

use std::fmt;

use serde::{Deserialize, Serialize};

/// What went wrong, for the client to react to.
///
/// The HTTP status of the response says the same thing, less precisely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The request is malformed, or its content is invalid (400).
    BadRequest,
    /// No valid session, or the login failed (401).
    Unauthorized,
    /// The session is valid, but its user lacks a permission (403).
    Forbidden,
    /// The requested resource doesn't exist (404).
    NotFound,
    /// The request conflicts with the current state, e.g. a handle already taken (409).
    Conflict,
    /// The operation was cancelled before it changed anything (409).
    Cancelled,
    /// A service the server relies on, such as ManiaExchange, failed (502).
    Upstream,
    /// Anything else (500).
    Internal,
}

impl ErrorCode {
    /// The HTTP status code that goes with this error.
    pub fn status(self) -> u16 {
        match self {
            Self::BadRequest => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::Conflict | Self::Cancelled => 409,
            Self::Upstream => 502,
            Self::Internal => 500,
        }
    }
}

/// The body of every error response.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
pub struct ApiError {
    /// What went wrong.
    pub code: ErrorCode,
    /// A message to show to the user.
    pub message: String,
}

impl ApiError {
    /// Builds an error.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
